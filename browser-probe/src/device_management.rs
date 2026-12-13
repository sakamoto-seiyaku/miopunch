//! Browser action-specific decisions use the shared request/signature journal
//! and the same real member/control paths as the Native adapter.
use super::*;
use crate::{
    admission_history_wire::HistoryCheckpoint,
    data_stream::DataStream,
    device_operation::{
        ApprovalContext, ApprovalDecision, DEVICE_ALPN, DEVICE_RESULT_ALPN, DeviceAction,
        DeviceApproval, DeviceOperation, OperationEntry, OperationJournal,
    },
    device_protocol::{
        DepartureDelivery, DeviceReply, DeviceRequest, RemovalNotice, ResultReply, ResultRequest,
        read_message, write_exchange,
    },
    recovery_card::RecoveryCard,
    service_protocol::{ServiceBundle, read_guest, write_guest},
};

/// The operation journal can contain full signed receipt histories. Browser
/// snapshots share the exact journal and its successful verification until a
/// writer changes it. Reopening storage always verifies the decoded journal.
#[derive(Clone, Default)]
pub(super) struct SavedOperations(Arc<JournalSnapshot>);

#[derive(Clone, Default)]
struct JournalSnapshot {
    journal: OperationJournal,
    verified: std::sync::OnceLock<NetworkAnchor>,
}

impl From<OperationJournal> for SavedOperations {
    fn from(journal: OperationJournal) -> Self {
        Self(Arc::new(JournalSnapshot {
            journal,
            verified: Default::default(),
        }))
    }
}

impl std::ops::Deref for SavedOperations {
    type Target = OperationJournal;

    fn deref(&self) -> &OperationJournal {
        &self.0.journal
    }
}

impl std::ops::DerefMut for SavedOperations {
    fn deref_mut(&mut self) -> &mut OperationJournal {
        let snapshot = Arc::make_mut(&mut self.0);
        snapshot.verified.take();
        &mut snapshot.journal
    }
}

impl SavedOperations {
    pub(super) fn verify(&self, anchor: NetworkAnchor) -> std::io::Result<()> {
        if self.0.verified.get() != Some(&anchor) {
            self.0.journal.verify(anchor)?;
            let _ = self.0.verified.set(anchor);
        }
        Ok(())
    }
}

impl Serialize for SavedOperations {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.journal.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SavedOperations {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        OperationJournal::deserialize(deserializer).map(Into::into)
    }
}

// The wire binding separates purposes (departure, removal, result). Never
// append these uncommitted originals to the membership ledger page by page.
impl BrowserGate {
    pub(super) async fn save_decision_page(&self, page: HistoryCheckpoint) -> std::io::Result<()> {
        self.update_saved_owned(move |saved| {
            if page.binding.anchor != saved.invitation()?.anchor {
                return Err(rejected());
            }
            saved
                .decision_pages
                .retain(|prior| prior.binding != page.binding);
            // Dropping an old cursor loses only a resume optimization.
            if saved.decision_pages.len() >= 32 {
                saved.decision_pages.remove(0);
            }
            saved.decision_pages.push(page);
            Ok(())
        })
        .await
        .map_err(|cause| std::io::Error::other(format!("{cause:?}")))
    }
}

impl SavedNode {
    pub(super) fn decision_page(
        &self,
        peer: VerifyingKey,
        purpose: u64,
        request: Option<[u8; 16]>,
    ) -> Option<HistoryCheckpoint> {
        self.decision_pages
            .iter()
            .rev()
            .find(|page| {
                page.binding.provider == *peer.as_bytes()
                    && page.binding.generation == purpose
                    && request.is_none_or(|id| id == page.binding.request)
            })
            .cloned()
    }

    pub(super) fn clear_decision_page(&mut self, peer: VerifyingKey, purpose: u64, id: Hash) {
        self.decision_pages.retain(|page| {
            page.binding.provider != *peer.as_bytes()
                || page.binding.generation != purpose
                || page.authorization != id
        });
    }

    fn operation_projection(
        &self,
        entry: &OperationEntry,
        auth: &ManagementAuth,
    ) -> serde_json::Value {
        let local = self.identity();
        let mut view = entry.view(local, auth);
        if let Ok(routes) = entry.confirmation_routes(auth, local, self.creator_seed.is_some()) {
            view["confirmation_routes"] = serde_json::json!(routes);
        }
        view
    }

    fn propose_device_operation(
        &mut self,
        action: DeviceAction,
        target: VerifyingKey,
    ) -> Result<String, JsValue> {
        let anchor = self.invitation()?.anchor;
        if self.records.is_empty() {
            return Err(error(
                "management history is unavailable; sync and retry the proposal",
            ));
        }
        let access = self.service_access().map_err(|cause| {
            let detail = cause.as_string().unwrap_or_default();
            error(format!(
                "cannot verify service evidence for the current management history; sync and retry: {detail}"
            ))
        })?;
        let operation =
            DeviceOperation::propose_from_access(anchor, &access, action, target).map_err(error)?;
        let id = operation.id;
        self.operations.retain(operation).map_err(error)?;
        self.operation_view(id)
    }

    pub(super) fn approved_operation(
        &self,
        approval: DeviceApproval,
        receipt: Records,
    ) -> Result<Self, JsValue> {
        let mut next = self.clone();
        next.operations
            .approve(approval.clone(), receipt.clone())
            .map_err(error)?;
        let (next, policy_error) = next.with_service_bundle(&ServiceBundle {
            management: receipt,
            services: Vec::new(),
        })?;
        if let Some(policy_error) = policy_error {
            return Err(error(policy_error));
        }
        let auth = next.verify()?.ok_or_else(rejected)?;
        if !auth.contains_operation(approval.record_id()) {
            return Err(rejected());
        }
        Ok(next)
    }
    pub(super) fn approval_history(&self, approval: &DeviceApproval) -> Records {
        let mut records = self.records.to_vec();
        if !records
            .iter()
            .any(|(h, _)| Hash::digest(h) == approval.record_id())
        {
            records.push((approval.record.clone(), None));
        }
        records
    }
}

impl BrowserNetwork {
    pub(super) fn require_device_ready(&self) -> Result<(), JsValue> {
        let saved = self.gate.service_snapshot()?;
        if self.lease.is_none()
            || saved.invitation.is_none()
            || matches!(
                saved.stage(),
                "AwaitingRecoverySave"
                    | "ReplacementPaused"
                    | "RestoringAuthorization"
                    | "AwaitingManagementRecovery"
            )
        {
            return Err(error(
                "completed local setup required for this device action",
            ));
        }
        Ok(())
    }
    pub(super) async fn connect_device_control(
        &self,
        target: iroh_base::EndpointId,
        alpn: &[u8],
    ) -> Result<ControlOwner, JsValue> {
        self.check_store().await?;
        let address = self.target_address(target)?;
        let deadline = n0_future::time::Instant::now() + self.caller_budget;
        let control = self
            .endpoint
            .connect_control_with_opts(
                address,
                alpn,
                iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline),
            )
            .await
            .map_err(error)?
            .await
            .map_err(error)?;
        Ok(Arc::new(control).retain_control())
    }
    async fn commit_device_operation(
        &mut self,
        id: Hash,
        context: ApprovalContext,
        card: Option<&RecoveryCard>,
    ) -> Result<String, JsValue> {
        self.require_device_ready()?;
        let result = self
            .gate
            .update_saved(|saved| {
                let auth = saved.verify()?.ok_or_else(rejected)?;
                let anchor = saved.invitation()?.anchor;
                let approval = match saved
                    .operations
                    .approval_decision(id, anchor, &auth, saved.identity(), context)
                    .map_err(error)?
                {
                    ApprovalDecision::Reuse(approval) => approval.clone(),
                    ApprovalDecision::SignDaily(pending) => pending
                        .sign(&SigningKey::from_bytes(&saved.key))
                        .map_err(error)?,
                    ApprovalDecision::SignGenesis(pending) => {
                        let seed = if let Some(card) = card {
                            if card.anchor() != anchor {
                                return Err(error("card belongs to another network"));
                            }
                            card.credential().0
                        } else {
                            saved.creator_seed.ok_or_else(|| {
                                error("this node does not hold the genesis credential")
                            })?
                        };
                        pending
                            .sign(&SigningKey::from_bytes(&seed))
                            .map_err(error)?
                    }
                };
                let receipt = saved.approval_history(&approval);
                *saved = saved.approved_operation(approval, receipt)?;
                saved.operation_view(id)
            })
            .await?;
        self.files.enforce_access();
        Ok(result)
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub async fn propose_device_operation(
        &mut self,
        action: String,
        target: String,
    ) -> Result<String, JsValue> {
        self.require_device_ready()?;
        let action: DeviceAction =
            serde_json::from_value(serde_json::Value::String(action)).map_err(error)?;
        let target = target.parse().map_err(error)?;
        self.gate
            .update_saved(|saved| saved.propose_device_operation(action, target))
            .await
    }
    pub fn device_operations(&self) -> Result<String, JsValue> {
        if self.lease.is_none() {
            return Err(error("this node host is stopped"));
        }
        let saved = self.gate.service_snapshot()?;
        let auth = saved.verify()?.ok_or_else(rejected)?;
        Ok(saved.operation_state(&auth).to_string())
    }
    pub async fn confirm_device_operation(&mut self, operation: String) -> Result<String, JsValue> {
        self.commit_device_operation(
            operation.parse().map_err(error)?,
            ApprovalContext::ConfirmGenesis,
            None,
        )
        .await
    }
    pub async fn confirm_device_operation_offline(
        &mut self,
        operation: String,
        card: String,
        passphrase: Option<String>,
        paper_confirmed: Option<bool>,
    ) -> Result<String, JsValue> {
        let card = onboarding::import_recovery_card(&card, passphrase.as_deref(), paper_confirmed)?;
        self.commit_device_operation(
            operation.parse().map_err(error)?,
            ApprovalContext::ConfirmGenesis,
            Some(&card),
        )
        .await
    }
    pub async fn execute_device_operation(&mut self, operation: String) -> Result<String, JsValue> {
        self.commit_device_operation(
            operation.parse().map_err(error)?,
            ApprovalContext::Daily,
            None,
        )
        .await
    }
    pub async fn request_device_confirmation(
        &mut self,
        operation: String,
        custodian: String,
    ) -> Result<String, JsValue> {
        self.refresh_service_snapshot().await?;
        self.require_device_ready()?;
        let id = operation.parse().map_err(error)?;
        let entry = self.saved.operations.get(id).map_err(error)?;
        let auth = self.saved.verify()?.ok_or_else(rejected)?;
        let peer: VerifyingKey = custodian.parse().map_err(error)?;
        let routes = entry
            .confirmation_routes(
                &auth,
                self.saved.identity(),
                self.saved.creator_seed.is_some(),
            )
            .map_err(error)?;
        if !routes.request.contains(&peer) {
            return Err(rejected());
        }
        let operation = entry.operation.clone();
        let connection = self
            .connect_target(
                iroh_base::EndpointId::from_bytes(peer.as_bytes()).map_err(error)?,
                DEVICE_ALPN,
            )
            .await?;
        let _close = RequestConnection(Some(connection.clone()));
        let mut stream = DataStream::open(&connection).await.map_err(error)?;
        write_exchange(
            &mut stream,
            &DeviceRequest::Confirm {
                operation: operation.clone(),
            },
            &self.saved.service_bundle(),
        )
        .await
        .map_err(error)?;
        let reply: DeviceReply = read_message(&mut stream).await.map_err(error)?;
        let history = ServiceBundle::read_verified(&mut stream, self.saved.invitation()?.anchor)
            .await
            .map_err(error)?;
        let policy_error = self
            .gate
            .update_saved(|saved| {
                let (mut next, policy_error) = saved.with_service_bundle(&history)?;
                if let Some(approval) = reply.approval {
                    approval
                        .verify(&operation, next.invitation()?.anchor)
                        .map_err(error)?;
                    let receipt = next.approval_history(&approval);
                    next = next.approved_operation(approval, receipt)?;
                }
                *saved = next;
                Ok(policy_error)
            })
            .await?;
        self.files.enforce_access();
        if let Some(policy_error) = policy_error {
            return Err(error(policy_error));
        }
        stream.finish().map_err(error)?;
        self.gate.service_snapshot()?.operation_view(id)
    }
    pub async fn collect_device_result(
        &mut self,
        operation: String,
        custodian: String,
    ) -> Result<String, JsValue> {
        self.refresh_service_snapshot().await?;
        let id = operation.parse().map_err(error)?;
        let operation = self
            .saved
            .operations
            .get(id)
            .map_err(error)?
            .operation
            .clone();
        if operation.description.initiator != self.saved.identity() {
            return Err(rejected());
        }
        let connection = self
            .connect_device_control(custodian.parse().map_err(error)?, DEVICE_RESULT_ALPN)
            .await?;
        let _close = RequestConnection(Some(connection.clone()));
        let exchange = connection.open_control_exchange().await.map_err(error)?;
        write_guest(&exchange, &ResultRequest { operation: id })
            .await
            .map_err(error)?;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
        let previous = self
            .saved
            .decision_page(peer, 2, Some(operation.description.nonce));
        let reply = ResultReply::receive(&exchange, &operation, peer, previous, |page| {
            self.gate.save_decision_page(page)
        })
        .await
        .map_err(error)?;
        exchange.finish_send().await.map_err(error)?;
        if let Some(approval) = reply.approval {
            self.gate
                .update_saved(|saved| {
                    approval
                        .verify(&operation, saved.invitation()?.anchor)
                        .map_err(error)?;
                    let record = approval.record_id();
                    *saved = saved.approved_operation(approval, reply.history.management)?;
                    saved.clear_decision_page(peer, 2, record);
                    Ok(())
                })
                .await?;
            self.files.enforce_access();
        } else if !reply.history.management.is_empty() || !reply.history.services.is_empty() {
            return Err(rejected());
        }
        self.gate.service_snapshot()?.operation_view(id)
    }
}

impl SavedNode {
    fn operation_view(&self, id: Hash) -> Result<String, JsValue> {
        let auth = self.verify()?.ok_or_else(rejected)?;
        let entry = self.operations.get(id).map_err(error)?;
        Ok(self.operation_projection(entry, &auth).to_string())
    }

    pub(super) fn operation_state(&self, auth: &ManagementAuth) -> serde_json::Value {
        serde_json::json!({"operations":self.operations.entries.iter().map(|e| self.operation_projection(e, auth)).collect::<Vec<_>>(),
            "holds_genesis":self.creator_seed.is_some()})
    }
}

pub(super) async fn serve_departure(
    connection: &ControlOwner,
    gate: &BrowserGate,
    files: &std::rc::Rc<files::BrowserFiles>,
    deadline: n0_future::time::Instant,
) -> Result<(), JsValue> {
    use n0_future::time::{Instant, timeout};
    let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
    let (exchange, delivery) = timeout(deadline.saturating_duration_since(Instant::now()), async {
        let exchange = connection.accept_control_exchange().await.map_err(error)?;
        let saved = gate.service_snapshot()?;
        let delivery = DepartureDelivery::receive(
            &exchange,
            saved.invitation()?.anchor,
            peer,
            saved.decision_page(peer, 0, None),
            |page| gate.save_decision_page(page),
        )
        .await
        .map_err(error)?;
        Ok::<_, JsValue>((exchange, delivery))
    })
    .await
    .map_err(error)??;
    gate.update_saved(|saved| {
        if saved.stage() != "Complete" {
            return Err(rejected());
        }
        let auth = saved.verify()?.ok_or_else(rejected)?;
        if let Some(management) = delivery
            .verify(saved.invitation()?.anchor, &auth, saved.identity(), peer)
            .map_err(error)?
        {
            let (next, policy_error) = saved.with_service_bundle(&ServiceBundle {
                management,
                services: Vec::new(),
            })?;
            if let Some(policy_error) = policy_error {
                return Err(error(policy_error));
            }
            *saved = next;
        }
        saved.clear_decision_page(peer, 0, delivery.approval.record_id());
        Ok(())
    })
    .await?;
    files.enforce_access();
    timeout(deadline.saturating_duration_since(Instant::now()), async {
        write_guest(&exchange, &delivery.approval.record_id())
            .await
            .map_err(error)?;
        connection.revocation_handle().closed().await;
        Ok::<_, JsValue>(())
    })
    .await
    .map_err(error)?
}

pub(super) async fn serve_removal_notice(
    connection: &ControlOwner,
    gate: &BrowserGate,
    deadline: n0_future::time::Instant,
) -> Result<(), JsValue> {
    use n0_future::time::{Instant, timeout};
    timeout(deadline.saturating_duration_since(Instant::now()), async {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
        let exchange = connection.accept_control_exchange().await.map_err(error)?;
        let grant: Hash = read_guest(&exchange).await.map_err(error)?;
        let saved = gate.service_snapshot()?;
        if saved.stage() != "Complete" {
            return Err(rejected());
        }
        let auth = saved.verify()?.ok_or_else(rejected)?;
        let notice = auth
            .removal_decision(grant, peer)
            .map(|decision| RemovalNotice::new(decision, &saved.records))
            .transpose()
            .map_err(error)?;
        RemovalNotice::respond(&exchange, notice)
            .await
            .map_err(error)?;
        exchange.finish_send().await.map_err(error)?;
        connection.revocation_handle().closed().await;
        Ok(())
    })
    .await
    .map_err(error)?
}

pub(super) async fn serve_device(
    connection: &Connection,
    gate: &BrowserGate,
    files: &std::rc::Rc<files::BrowserFiles>,
) -> Result<(), JsValue> {
    gate.qualified_snapshot(connection).await?;
    let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
    let mut stream = DataStream::accept(connection).await.map_err(error)?;
    let request: DeviceRequest = read_message(&mut stream).await.map_err(error)?;
    let history =
        ServiceBundle::read_verified(&mut stream, gate.service_snapshot()?.invitation()?.anchor)
            .await
            .map_err(error)?;
    gate.apply_exchange_history(&history, files).await?;
    let (reply, history) = gate
        .update_saved(|next| {
            let DeviceRequest::Confirm { operation } = request;
            let auth = next.verify()?.ok_or_else(rejected)?;
            if operation.description.initiator != peer
                || !operation.requires_genesis()
                || !auth.nodes().iter().any(|(id, _)| *id == peer)
            {
                return Err(rejected());
            }
            match next.operations.get(operation.id) {
                Ok(entry) if entry.operation != operation => return Err(rejected()),
                Ok(_) => {}
                Err(_) => {
                    operation
                        .check_current(next.invitation()?.anchor, &auth)
                        .map_err(error)?;
                    if next.creator_seed.is_none() {
                        return Err(error("this node does not hold the genesis credential"));
                    }
                    next.operations.retain(operation.clone()).map_err(error)?;
                }
            }
            let approval = next
                .operations
                .get(operation.id)
                .map_err(error)?
                .approval
                .clone();
            if let Some(approval) = &approval {
                let receipt = next.approval_history(approval);
                *next = next.approved_operation(approval.clone(), receipt)?;
            }
            Ok((DeviceReply { approval }, next.service_bundle()))
        })
        .await?;
    files.enforce_access();
    write_exchange(&mut stream, &reply, &history)
        .await
        .map_err(error)?;
    stream.finish().map_err(error)?;
    let _ = n0_future::time::timeout(Duration::from_secs(5), connection.closed()).await;
    Ok(())
}

pub(super) async fn serve_result(
    connection: &ControlOwner,
    gate: &BrowserGate,
) -> Result<(), JsValue> {
    let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
    let exchange = connection.accept_control_exchange().await.map_err(error)?;
    let request: ResultRequest = read_guest(&exchange).await.map_err(error)?;
    let saved = gate.installed().await?;
    let entry = saved.operations.get(request.operation).map_err(error)?;
    ResultReply::respond(&exchange, &request, peer, entry)
        .await
        .map_err(error)?;
    exchange.finish_send().await.map_err(error)?;
    let _ = n0_future::time::timeout(
        Duration::from_secs(5),
        connection.revocation_handle().closed(),
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_action::ManagementAction;
    use crate::management_auth::{ServiceFrontierCutoff, fixtures};
    use crate::service_policy::{Service, ServiceAccess, ServiceAction, ServiceLedger};

    #[test]
    fn browser_demotion_binds_the_same_observed_head_as_the_native_proposal() {
        let mut saved = SavedNode::fresh(*SigningKey::generate().as_bytes());
        saved.create().unwrap();
        let root = SigningKey::from_bytes(&saved.creator_seed.unwrap());
        let target = saved.identity();
        let anchor = saved.invitation().unwrap().anchor;
        let pool = saved
            .service_access()
            .unwrap()
            .sign_virtual_network_pool(
                &root,
                "10.0.5.0/24".parse().unwrap(),
                "fd23:45::/48".parse().unwrap(),
            )
            .unwrap();
        let expected = ServiceFrontierCutoff::from_heads([Hash::digest(&pool)]).unwrap();
        saved.services = vec![pool].into();
        let auth = saved.verify().unwrap().unwrap();
        let native_access = ServiceAccess {
            local: target,
            ledger: ServiceLedger::replay(anchor, &auth, &saved.services).unwrap(),
            auth: auth.as_ref().clone(),
        };
        let action = DeviceAction::DemoteAdministrator;
        let native =
            DeviceOperation::propose_from_access(anchor, &native_access, action, target).unwrap();
        saved.propose_device_operation(action, target).unwrap();
        let browser = &saved.operations.entries[0].operation;
        for operation in [&native, browser] {
            assert_eq!(
                operation.description.service_frontier_cutoff.as_ref(),
                Some(&expected)
            );
            let approval = operation.approve(anchor, &auth, &root).unwrap();
            approval.verify(operation, anchor).unwrap();
            let original = fixtures::author(
                &auth,
                &root,
                ManagementAction::DemoteAdministrator(target),
                Some(expected.clone()),
                operation.description.nonce,
                None,
            );
            assert_eq!(approval.record, original.header());
        }
    }

    #[test]
    fn browser_demotion_requires_a_view_for_this_management_version_before_journaling() {
        let local = SigningKey::generate();
        let peer = SigningKey::generate();
        let mut before = SavedNode::fresh(*local.as_bytes());
        before.create().unwrap();
        let anchor = before.invitation().unwrap().anchor;
        let grant = before
            .author_action(
                &before.verify().unwrap().unwrap(),
                &local,
                ManagementAction::AddMember(peer.verifying_key()),
            )
            .unwrap();
        let mut after = before.merge_records(vec![(grant, None)]).unwrap();
        let access = after.service_access().unwrap();
        let declaration = access
            .ledger
            .author(
                anchor,
                &access.auth,
                &peer,
                ServiceAction::Declare {
                    provider: peer.verifying_key(),
                    service: Service::Files,
                    previous: None,
                    capable: true,
                    enabled: true,
                },
            )
            .unwrap();
        after.services = vec![declaration].into();
        after.service_access().unwrap();
        // Same signed originals and cached view, but the grant is not present yet.
        before.services = after.services.clone();
        let action = DeviceAction::DemoteAdministrator;
        let target = local.verifying_key();
        let failure = before.propose_device_operation(action, target).unwrap_err();
        assert!(failure.as_string().unwrap().contains("sync and retry"));
        assert!(before.operations.entries.is_empty());
        before.records = after.records;
        before.propose_device_operation(action, target).unwrap();
        assert!(
            before.operations.entries[0]
                .operation
                .description
                .service_frontier_cutoff
                .is_some()
        );
    }
}

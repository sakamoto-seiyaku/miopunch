//! Browser administrator adapter. Approval, signed grant and precode count are
//! committed together by the same strict IndexedDB snapshot transaction.
use super::*;
use crate::admission_progress::{
    AdmissionHistoryEntry, AdmissionReceipt, RECEIPT_DONE, RECEIPT_PROVE, RECEIPT_STOP,
    RECENT_ADMISSION_ATTEMPTS,
};
use crate::admission_request_wire::AdmissionRequestWire;
use crate::management_action::ManagementAction;
use crate::node_control_backup::{
    ADMISSION_RETENTION, AdmissionLedger, CompletionReceipt, admission_evictions,
};
use p2panda_core::SigningKey;

pub(super) use crate::node_control_backup::{SavedApproval as Approval, SavedCode as Code};
fn now() -> Result<u64, JsValue> {
    n0_future::time::SystemTime::now()
        .duration_since(n0_future::time::SystemTime::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(error)
}

impl SavedNode {
    pub(super) fn verify_ledger(&self) -> Result<(), JsValue> {
        AdmissionLedger::verify_results(&self.codes, &self.approvals, &self.completion_receipts)
            .map_err(error)
    }

    /// The new active row is already staged in the writer's private snapshot.
    /// On overflow the whole edit (including any quota increment) rolls back.
    fn trim_admission_results(&mut self, now: u64) -> Result<(), JsValue> {
        if self.codes.len() <= ADMISSION_RETENTION && self.approvals.len() <= ADMISSION_RETENTION {
            return Ok(());
        }
        let codes = self
            .codes
            .iter()
            .map(|code| {
                let retired = code.revoked
                    || code.stopped
                    || code.expires <= now
                    || code.limit.is_some_and(|limit| code.used >= limit);
                (&code.token, retired)
            })
            .collect::<Vec<_>>();
        let deliveries = self
            .approvals
            .iter()
            .map(|entry| (entry.code.as_ref(), entry.complete || entry.rejected))
            .collect::<Vec<_>>();
        let evict = admission_evictions(&codes, &deliveries);
        if self.codes.len() - evict.codes.len() > ADMISSION_RETENTION
            || self.approvals.len() - evict.deliveries.len() > ADMISSION_RETENTION
        {
            return Err(error("no admission slot is available"));
        }
        for index in evict.deliveries.into_iter().rev() {
            self.approvals.remove(index);
        }
        for index in evict.codes.into_iter().rev() {
            self.codes.remove(index);
        }
        Ok(())
    }

    // Only the receipt protocol may use independent evidence. A missing
    // delivery never becomes an approval, even after a successful proof.
    fn receipt_delivery(&self, receipt: CompletionReceipt) -> Result<Option<usize>, JsValue> {
        if let Some(index) = self.approval_index(receipt.applicant, receipt.request) {
            let entry = &self.approvals[index];
            if entry.authorization == Some(receipt.authorization)
                && (entry.complete || entry.delivery_phase == Some(2))
            {
                return Ok(Some(index));
            }
        }
        self.completion_receipts
            .contains(&receipt)
            .then_some(None)
            .ok_or_else(rejected)
    }

    fn complete_delivery(
        &mut self,
        index: usize,
        receipt: CompletionReceipt,
    ) -> Result<(), JsValue> {
        let entry = &mut self.approvals[index];
        if entry.authorization != Some(receipt.authorization)
            || entry.applicant != receipt.applicant
            || entry.request != receipt.request
        {
            return Err(rejected());
        }
        if !entry.complete {
            if entry.delivery_phase != Some(2) {
                return Err(rejected());
            }
            entry.complete = true;
            entry.delivery_phase = Some(3);
            receipt.retain(&mut self.completion_receipts);
        }
        Ok(())
    }
}

// Admission exchanges share the dispatcher with other protocols. No handler
// holds the state writer while waiting for the applicant on the network.
pub(super) struct AdmissionService {
    manual: tokio::sync::broadcast::Sender<Result<&'static str, String>>,
    precode: tokio::sync::broadcast::Sender<Result<&'static str, String>>,
    pub(super) receipt_ready: std::rc::Rc<tokio::sync::Notify>,
}

impl AdmissionService {
    pub(super) fn start(
        incoming: &incoming::IncomingDispatcher,
        gate: &BrowserGate,
        files: &std::rc::Rc<files::BrowserFiles>,
        budget: Duration,
    ) -> Self {
        let (manual, _) = tokio::sync::broadcast::channel(1);
        let (precode, _) = tokio::sync::broadcast::channel(1);
        for (protocol, results) in [(REQUEST_ALPN, &manual), (PRECODE_REQUEST_ALPN, &precode)] {
            let gate = gate.clone();
            let files = files.clone();
            let results = results.clone();
            incoming.install_active(
                protocol,
                4,
                move || budget,
                move |accepting, deadline| {
                    let gate = gate.clone();
                    let files = files.clone();
                    let results = results.clone();
                    async move {
                        let result = receive_admission(accepting, deadline, &gate, &files).await;
                        let _ = results.send(result.map_err(|cause| {
                            cause
                                .as_string()
                                .unwrap_or_else(|| "admission failed".into())
                        }));
                    }
                },
            );
        }
        let receipt_gate = gate.clone();
        incoming.install_active(
            ADMISSION_RECEIPT_ALPN,
            4,
            move || budget,
            move |accepting, deadline| {
                let gate = receipt_gate.clone();
                async move {
                    let _ = receive_receipt(accepting, deadline, &gate).await;
                }
            },
        );
        Self {
            manual,
            precode,
            receipt_ready: Default::default(),
        }
    }

    pub(super) fn start_receipts(&self, network: &BrowserNetwork, lease: u32) {
        let gate = network.gate.clone();
        let coordinator = network.connection_coordinator();
        let budget = network.caller_budget;
        let cancel = network.incoming.cancellation();
        let receipt_ready = self.receipt_ready.clone();
        wasm_bindgen_futures::spawn_local(async move {
            loop {
                let work = async {
                    let pending = read_admission_receipts(lease)
                        .await?
                        .as_string()
                        .ok_or_else(rejected)?;
                    let pending: std::collections::BTreeMap<String, iroh_base::EndpointId> =
                        serde_json::from_str(&pending).map_err(error)?;
                    let mut retry = false;
                    for (wire, contact) in pending {
                        let receipt = AdmissionReceipt::decode(
                            hex::decode(wire)
                                .map_err(error)?
                                .try_into()
                                .map_err(|_| rejected())?,
                        );
                        let delivery = async {
                            let saved = gate.installed().await?;
                            if saved.receipt_material(receipt, contact)?.is_none() {
                                return Ok("stopped");
                            }
                            let target = saved.address_for(contact)?;
                            let deadline = n0_future::time::Instant::now() + budget;
                            let attempt = crate::connection_coordinator::AttemptContext::new(
                                deadline,
                                cancel.clone(),
                            );
                            let connection = coordinator
                                .connect_control_alpn(target, ADMISSION_RECEIPT_ALPN, attempt)
                                .await
                                .map_err(error)?;
                            let _scope = RequestConnection(Some(connection.clone()));
                            let saved = gate.service_snapshot()?;
                            let Some((scope, secret)) = saved.receipt_material(receipt, contact)?
                            else {
                                return Ok("stopped");
                            };
                            submit_receipt(&connection, receipt, &scope, &secret, deadline).await
                        }
                        .await;
                        match delivery {
                            Ok(status) => {
                                settle_receipt(&gate, lease, receipt).await?;
                                gate.record_receipt(serde_json::json!({
                                    "request_id":hex::encode(receipt.request_id), "status":status,
                                }));
                            }
                            Err(_) => retry = true,
                        }
                    }
                    Ok::<bool, JsValue>(retry)
                };
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    result = work => result,
                };
                if result.unwrap_or(true) {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = n0_future::time::sleep(Duration::from_secs(2)) => {}
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = receipt_ready.notified() => {}
                    }
                }
            }
        });
    }
}

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = readAdmissionReceipts)]
    async fn read_admission_receipts(lease: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = settleAdmissionReceipt)]
    async fn settle_admission_receipt(lease: u32, wire: String) -> Result<JsValue, JsValue>;
}

pub(super) async fn settle_receipt(
    gate: &BrowserGate,
    lease: u32,
    receipt: AdmissionReceipt,
) -> Result<(), JsValue> {
    settle_admission_receipt(lease, hex::encode(receipt.encode())).await?;
    gate.update_saved_owned(move |saved| {
        if saved.admission_history.as_ref().is_some_and(|history| {
            history.binding.request == receipt.request_id
                && history.authorization == receipt.authorization
                && history.binding.anchor.genesis == receipt.genesis
        }) {
            saved.admission_history = None;
        }
        Ok(())
    })
    .await?;
    Ok(())
}

impl SavedNode {
    pub(super) fn receipt_material(
        &self,
        receipt: AdmissionReceipt,
        contact: iroh_base::EndpointId,
    ) -> Result<Option<(AdmissionScope, AdmissionSecret)>, JsValue> {
        let invitation = self.invitation()?;
        let provider = VerifyingKey::from_bytes(contact.as_bytes()).map_err(error)?;
        if receipt.genesis != invitation.anchor.genesis
            || !self.verify()?.is_some_and(|auth| {
                auth.nodes().contains(&(provider, Access::manage()))
                    && auth.membership_authorization_valid(receipt.authorization, self.identity())
            })
        {
            return Ok(None);
        }
        if self.replacement_source.is_some() {
            return Err(rejected());
        }
        let scope = AdmissionScope::new(*invitation.anchor.root.as_bytes(), self.generation);
        Ok(Some((
            scope,
            AdmissionSecret::from_saved(self.secret.ok_or_else(rejected)?),
        )))
    }
}

pub(super) async fn submit_receipt(
    connection: &ControlOwner,
    receipt: AdmissionReceipt,
    scope: &AdmissionScope,
    secret: &AdmissionSecret,
    deadline: n0_future::time::Instant,
) -> Result<&'static str, JsValue> {
    until(deadline, async {
        let exchange = connection.open_control_exchange().await.map_err(error)?;
        send_fixed(&exchange, &receipt.encode()).await?;
        exchange.finish_send().await.map_err(error)?;
        match &recv_fixed::<4>(&exchange).await? {
            RECEIPT_STOP => return Ok("stopped"),
            RECEIPT_PROVE => {}
            _ => return Err(rejected()),
        }
        let _proof = crate::admission_proof::prove_client(connection, scope, secret)
            .await
            .map_err(error)?;
        match &recv_fixed::<4>(&exchange).await? {
            RECEIPT_DONE => Ok("confirmed"),
            RECEIPT_STOP => Ok("stopped"),
            _ => Err(rejected()),
        }
    })
    .await
}

pub(super) async fn network_until<T>(
    deadline: n0_future::time::Instant,
    work: impl Future<Output = Result<T, JsValue>>,
) -> Result<T, JsValue> {
    let remaining = deadline.saturating_duration_since(n0_future::time::Instant::now());
    if remaining.is_zero() {
        return Err(admission_timeout());
    }
    n0_future::time::timeout(remaining, work)
        .await
        .map_err(|_| admission_timeout())?
}

/// The caller installs authorization before requesting the network material.
pub(super) async fn receive_material(
    exchange: &ControlExchange,
    auth_sent: impl FnOnce(),
) -> Result<[u8; 40], JsValue> {
    send_fixed(exchange, b"AUTH").await?;
    auth_sent();
    recv_fixed::<40>(exchange).await
}

/// SAVE follows the caller's completed local material and receipt transaction.
pub(super) async fn acknowledge_material(
    exchange: &ControlExchange,
    mut event: impl FnMut(&'static str),
) -> Result<(), JsValue> {
    send_fixed(exchange, b"SAVE").await?;
    event("SAVE-sent");
    exchange.finish_send().await.map_err(error)?;
    if &recv_fixed::<4>(exchange).await? != b"DONE" {
        return Err(rejected());
    }
    event("DONE-received");
    Ok(())
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub fn manual_invitation(&self) -> Result<String, JsValue> {
        let saved = self.gate.service_snapshot()?;
        saved.administrator()?;
        Ok(hex::encode(saved.own_invitation()?))
    }

    pub fn admission_requests(&self) -> String {
        self.gate
            .service_snapshot()
            .expect("installed browser node")
            .admission_requests()
            .to_string()
    }

    /// Recent locally handled requests, including historical delivery outcomes.
    pub fn admission_history(&self) -> String {
        self.gate
            .service_snapshot()
            .expect("installed browser node")
            .admission_history()
            .to_string()
    }

    pub async fn approve_admission(
        &mut self,
        applicant: String,
        request: String,
    ) -> Result<String, JsValue> {
        let (applicant, request) = parse_request(&applicant, &request)?;
        let id = self
            .gate
            .update_saved(|saved| {
                saved.admissions_open()?;
                let index = saved
                    .approval_index(applicant, request)
                    .ok_or_else(rejected)?;
                let auth = saved.administrator()?;
                saved.approve(index, auth)
            })
            .await?;
        self.files.enforce_access();
        Ok(id.to_string())
    }

    pub async fn reject_admission(
        &mut self,
        applicant: String,
        request: String,
    ) -> Result<(), JsValue> {
        let (applicant, request) = parse_request(&applicant, &request)?;
        self.gate
            .update_saved(|saved| {
                saved.administrator()?;
                let index = saved
                    .approval_index(applicant, request)
                    .ok_or_else(rejected)?;
                let approval = &mut saved.approvals[index];
                if approval.authorization.is_some() || approval.code.is_some() {
                    return Err(rejected());
                }
                approval.rejected = true;
                Ok(())
            })
            .await
    }

    /// Return bearer material only to the caller for trusted out-of-band delivery.
    pub async fn issue_precode(
        &mut self,
        expires_unix_seconds: u64,
        max_uses: Option<u64>,
    ) -> Result<String, JsValue> {
        self.issue_precode_with(expires_unix_seconds, max_uses, |code| Ok(hex::encode(code)))
            .await
    }

    pub async fn revoke_precode(&mut self, code: String) -> Result<(), JsValue> {
        self.gate
            .update_saved(|saved| {
                let token = saved.own_code(&code)?;
                saved
                    .codes
                    .iter_mut()
                    .find(|code| code.token == token)
                    .ok_or_else(rejected)?
                    .revoked = true;
                Ok(())
            })
            .await
    }

    pub fn precode_usage(&self, code: String) -> Result<u64, JsValue> {
        let saved = self.gate.service_snapshot()?;
        let token = saved.own_code(&code)?;
        saved
            .codes
            .iter()
            .find(|code| code.token == token)
            .map(|code| code.used)
            .ok_or_else(rejected)
    }

    /// Compatibility hook for hosts waiting on one completed exchange.
    /// Incoming requests are accepted independently of these calls.
    pub fn serve_admission(&self, precode: bool) -> Result<js_sys::Promise, JsValue> {
        self.administrator()?;
        let source = if precode {
            &self.admission.precode
        } else {
            &self.admission.manual
        };
        let mut results = source.subscribe();
        let budget = self.caller_budget;
        let cancellation = self.incoming.cancellation();
        Ok(wasm_bindgen_futures::future_to_promise(async move {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(error("browser node disconnected")),
                result = n0_future::time::timeout(budget, results.recv()) => {
                    let result = result.map_err(error)?.map_err(error)?.map_err(error)?;
                    Ok(JsValue::from_str(result))
                }
            }
        }))
    }
}

impl BrowserNetwork {
    pub(super) fn administrator(&self) -> Result<Arc<ManagementAuth>, JsValue> {
        self.gate.service_snapshot()?.administrator()
    }

    pub(super) async fn issue_precode_with(
        &self,
        expires: u64,
        limit: Option<u64>,
        prepare: impl FnOnce([u8; 128]) -> Result<String, JsValue>,
    ) -> Result<String, JsValue> {
        self.gate
            .update_saved(|saved| {
                saved.admissions_open()?;
                let auth = saved.administrator()?;
                let now = now()?;
                if !crate::precode_policy::valid_limits(expires, limit, now) {
                    return Err(rejected());
                }
                let origin = auth
                    .administrator_authorization_origin(saved.identity())
                    .ok_or_else(rejected)?;
                let token: [u8; 32] = rand::random();
                let mut code = [0; 128];
                code[..96].copy_from_slice(&saved.own_invitation()?);
                code[96..].copy_from_slice(&token);
                let result = prepare(code)?;
                saved.codes.push(Code {
                    token,
                    origin,
                    expires,
                    limit,
                    used: 0,
                    revoked: false,
                    stopped: false,
                });
                saved.trim_admission_results(now)?;
                Ok(result)
            })
            .await
    }
}

fn parse_request(applicant: &str, request: &str) -> Result<(VerifyingKey, [u8; 16]), JsValue> {
    let applicant = applicant.parse().map_err(error)?;
    let request = hex::decode(request)
        .map_err(error)?
        .try_into()
        .map_err(|_| rejected())?;
    Ok((applicant, request))
}

impl SavedNode {
    pub(super) fn admission_requests(&self) -> serde_json::Value {
        serde_json::json!(self.approvals.iter().map(|a| with_display_name(
            serde_json::json!({"applicant":a.applicant.to_string(),"request":hex::encode(a.request),
                "approved":a.authorization.is_some(),"rejected":a.rejected,"delivery_confirmed":a.complete}),
            self.device_naming.names.name(a.applicant),
        )).collect::<Vec<_>>())
    }

    pub(super) fn pending_admissions(&self) -> serde_json::Value {
        serde_json::json!(self.approvals.iter().filter(|a| a.authorization.is_none() && !a.rejected)
            .map(|a| with_display_name(
                serde_json::json!({"applicant":a.applicant.to_string(),"request_id":hex::encode(a.request)}),
                self.device_naming.names.name(a.applicant),
            ))
            .collect::<Vec<_>>())
    }

    pub(super) fn admission_history(&self) -> serde_json::Value {
        serde_json::json!(
            self.approvals
                .iter()
                .rev()
                .take(RECENT_ADMISSION_ATTEMPTS)
                .map(|approval| {
                    let entry = AdmissionHistoryEntry::from_evidence(
                        approval.applicant,
                        approval.request,
                        approval.authorization,
                        approval.rejected,
                        approval.complete,
                    );
                    with_display_name(
                        entry.public_json(),
                        self.device_naming.names.name(approval.applicant),
                    )
                })
                .collect::<Vec<_>>()
        )
    }

    pub(super) fn administrator(&self) -> Result<Arc<ManagementAuth>, JsValue> {
        let auth = self.verify()?.ok_or_else(rejected)?;
        if self.stage() != "Complete"
            || !auth.nodes().contains(&(self.identity(), Access::manage()))
        {
            return Err(rejected());
        }
        Ok(auth)
    }

    pub(super) fn own_invitation(&self) -> Result<[u8; 96], JsValue> {
        let anchor = self.invitation()?.anchor;
        let mut bytes = [0; 96];
        bytes[..32].copy_from_slice(anchor.root.as_bytes());
        bytes[32..64].copy_from_slice(anchor.genesis.as_bytes());
        bytes[64..].copy_from_slice(self.identity().as_bytes());
        Ok(bytes)
    }

    fn own_code(&self, code: &str) -> Result<[u8; 32], JsValue> {
        let bytes = hex::decode(code).map_err(error)?;
        if bytes.len() != 128 || bytes[..96] != self.own_invitation()? {
            return Err(rejected());
        }
        Ok(bytes[96..].try_into().unwrap())
    }

    fn approval_index(&self, applicant: VerifyingKey, request: [u8; 16]) -> Option<usize> {
        self.approvals
            .iter()
            .position(|a| (a.applicant, a.request) == (applicant, request))
    }

    fn approve(&mut self, index: usize, mut auth: Arc<ManagementAuth>) -> Result<Hash, JsValue> {
        let approval = &self.approvals[index];
        let applicant = approval.applicant;
        if approval.rejected || applicant == self.invitation()?.anchor.root {
            return Err(rejected());
        }
        if let Some(id) = approval.authorization {
            return auth
                .membership_authorization_valid(id, applicant)
                .then_some(id)
                .ok_or_else(rejected);
        }
        let existing = self
            .records
            .iter()
            .rev()
            .map(|(h, _)| Hash::digest(h))
            .find(|id| auth.membership_authorization_valid(*id, applicant));
        let id = if let Some(id) = existing {
            id
        } else {
            let header = self.author_action(
                &auth,
                &SigningKey::from_bytes(&self.key),
                ManagementAction::AddMember(applicant),
            )?;
            let id = Arc::make_mut(&mut auth).accept(&header).map_err(error)?;
            self.records.push((header, None));
            id
        };
        self.approvals[index].authorization = Some(id);
        self.approvals[index].delivery_phase = Some(1);
        Ok(id)
    }

    fn receive_request(&mut self, wire: AdmissionRequestWire) -> Result<Approval, JsValue> {
        self.admissions_open()?;
        let auth = self.administrator()?;
        if wire.binding[..96] != self.own_invitation()? {
            return Err(rejected());
        }
        let applicant = wire.applicant;
        let request = wire.binding[96..].try_into().unwrap();
        let token = wire.token;
        let index = if let Some(index) = self.approval_index(applicant, request) {
            if self.approvals[index].code != token {
                return Err(rejected());
            }
            index
        } else {
            if let Some(token) = token {
                if auth.known_removed(applicant)
                    && self.approvals.iter().any(|approval| {
                        approval.applicant == applicant
                            && approval.code == Some(token)
                            && approval.authorization.is_some()
                    })
                {
                    return Err(rejected());
                }
                self.redeem_code(token, &auth)?;
            }
            self.approvals.push(Approval {
                applicant,
                request,
                authorization: None,
                code: token,
                complete: false,
                rejected: false,
                delivery_phase: Some(0),
            });
            self.trim_admission_results(now()?)?;
            self.approvals.len() - 1
        };
        if token.is_some() {
            self.approve(index, auth)?;
        }
        if let Some(name) = wire.name {
            self.device_naming.names.remember(name);
        }
        Ok(self.approvals[index].clone())
    }

    fn redeem_code(&mut self, token: [u8; 32], auth: &ManagementAuth) -> Result<(), JsValue> {
        let identity = self.identity();
        let code = self
            .codes
            .iter_mut()
            .find(|code| code.token == token)
            .ok_or_else(rejected)?;
        let actual = self
            .approvals
            .iter()
            .filter(|a| a.code == Some(token) && a.authorization.is_some())
            .count() as u64;
        let policy = crate::precode_policy::RedemptionPolicy {
            expires: code.expires,
            max_uses: code.limit,
            used: code.used,
            stopped: code.stopped,
            revoked: code.revoked,
            ledger_consistent: code.used == actual,
            issuer_authorized: auth.administrator_authorization_valid(code.origin, identity),
        };
        if !policy.permits_new(now()?) {
            return Err(rejected());
        }
        code.used = code.used.checked_add(1).ok_or_else(rejected)?;
        Ok(())
    }

    fn verify_delivery(&self, authorization: Hash, applicant: VerifyingKey) -> Result<(), JsValue> {
        self.administrator()?
            .membership_authorization_valid(authorization, applicant)
            .then_some(())
            .ok_or_else(rejected)
    }
}

async fn until<T>(
    deadline: n0_future::time::Instant,
    work: impl std::future::Future<Output = Result<T, JsValue>>,
) -> Result<T, JsValue> {
    n0_future::time::timeout(
        deadline.saturating_duration_since(n0_future::time::Instant::now()),
        work,
    )
    .await
    .map_err(|_| error("admission delivery timed out"))?
}

async fn receive_receipt(
    accepting: iroh::endpoint::RestrictedAccepting,
    deadline: n0_future::time::Instant,
    gate: &BrowserGate,
) -> Result<(), JsValue> {
    let connection = until(deadline, async {
        Ok(Arc::new(
            accepting
                .with_caller_deadline(deadline)
                .into_control()
                .await
                .map_err(error)?,
        )
        .retain_control())
    })
    .await?;
    let _scope = RequestConnection(Some(connection.clone()));
    let (exchange, receipt) = until(deadline, async {
        let exchange = connection.accept_control_exchange().await.map_err(error)?;
        let receipt = AdmissionReceipt::decode(recv_fixed::<80>(&exchange).await?);
        Ok((exchange, receipt))
    })
    .await?;
    let applicant = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
    let completion = CompletionReceipt {
        applicant,
        request: receipt.request_id,
        authorization: receipt.authorization,
    };
    let matching_delivery = |saved: &SavedNode| {
        if saved.invitation()?.anchor.genesis != receipt.genesis {
            return Err(rejected());
        }
        saved.receipt_delivery(completion)
    };
    let saved = gate.installed().await?;
    let _ = matching_delivery(&saved)?;
    let held_proof;
    let response = if saved
        .verify_delivery(receipt.authorization, applicant)
        .is_ok()
    {
        let scope = AdmissionScope::new(
            *saved.invitation()?.anchor.root.as_bytes(),
            saved.generation,
        );
        let secret = AdmissionSecret::from_saved(saved.secret.ok_or_else(rejected)?);
        held_proof = until(deadline, async {
            send_fixed(&exchange, RECEIPT_PROVE).await?;
            crate::admission_proof::prove_server(&connection, &scope, &secret)
                .await
                .map_err(error)
        })
        .await?;
        gate.update_saved(|saved| {
            let index = matching_delivery(saved)?;
            if saved
                .verify_delivery(receipt.authorization, applicant)
                .is_err()
            {
                return Ok(RECEIPT_STOP);
            }
            if saved.generation != scope.secret_generation()
                || saved.secret.as_ref() != Some(secret.saved_bytes())
                || !held_proof.applies_to(&connection, &scope)
            {
                return Err(rejected());
            }
            if let Some(index) = index {
                saved.complete_delivery(index, completion)?;
            }
            Ok(RECEIPT_DONE)
        })
        .await?
    } else {
        RECEIPT_STOP
    };
    until(deadline, async {
        send_fixed(&exchange, response).await?;
        exchange.finish_send().await.map_err(error)?;
        connection.revocation_handle().closed().await;
        Ok(())
    })
    .await
}

async fn receive_admission(
    accepting: iroh::endpoint::RestrictedAccepting,
    deadline: n0_future::time::Instant,
    gate: &BrowserGate,
    files: &std::rc::Rc<files::BrowserFiles>,
) -> Result<&'static str, JsValue> {
    let connection = until(deadline, async {
        accepting
            .with_caller_deadline(deadline)
            .into_control()
            .await
            .map_err(error)
    })
    .await?;
    let connection = Arc::new(connection).retain_control();
    let _scope = RequestConnection(Some(connection.clone()));
    let (exchange, wire) = until(deadline, async {
        let exchange = connection.accept_control_exchange().await.map_err(error)?;
        let wire = crate::admission_request_wire::read(
            &exchange,
            connection.remote_id(),
            connection.alpn() == PRECODE_REQUEST_ALPN,
        )
        .await
        .map_err(error)?;
        Ok((exchange, wire))
    })
    .await?;

    let applicant = wire.applicant;
    let request = wire.binding[96..].try_into().unwrap();
    let approval = gate
        .update_saved(|saved| saved.receive_request(wire))
        .await?;
    files.enforce_access();
    let result = if let Some(authorization) = approval.authorization {
        let saved = gate.installed().await?;
        saved.verify_delivery(authorization, applicant)?;
        saved.admissions_open()?;
        let history = crate::admission_history_wire::History::new(authorization, &saved.records)
            .map_err(error)?;
        until(deadline, async {
            send_fixed(&exchange, &[history.status()]).await?;
            send_fixed(&exchange, &saved.generation.to_be_bytes()).await?;
            history.send(&exchange).await.map_err(error)?;
            if &recv_fixed::<4>(&exchange).await? != b"AUTH" {
                return Err(rejected());
            }
            Ok(())
        })
        .await?;
        let (generation, secret) = {
            let (mut current, mut write) = gate.write_node().await?;
            current.admissions_open()?;
            current.verify_delivery(authorization, applicant)?;
            if current.generation != saved.generation {
                return Err(rejected());
            }
            let index = current
                .approval_index(applicant, request)
                .ok_or_else(rejected)?;
            let approval = &mut current.approvals[index];
            if !approval.complete && approval.delivery_phase != Some(2) {
                approval.delivery_phase = Some(2);
                write.commit(&current).await?;
            }
            (current.generation, current.secret.ok_or_else(rejected)?)
        };
        until(deadline, async {
            send_fixed(&exchange, &generation.to_be_bytes()).await?;
            send_fixed(&exchange, &secret).await
        })
        .await?;
        if &until(deadline, recv_fixed::<4>(&exchange)).await? != b"SAVE" {
            return Err(rejected());
        }
        gate.update_saved(|current| {
            current.verify_delivery(authorization, applicant)?;
            if current.generation != generation || current.secret != Some(secret) {
                return Err(rejected());
            }
            let index = current
                .approval_index(applicant, request)
                .ok_or_else(rejected)?;
            current.complete_delivery(
                index,
                CompletionReceipt {
                    applicant,
                    request,
                    authorization,
                },
            )
        })
        .await?;
        until(deadline, send_fixed(&exchange, b"DONE")).await?;
        "Complete"
    } else if approval.rejected {
        until(deadline, send_fixed(&exchange, &[2])).await?;
        "Rejected"
    } else {
        until(deadline, send_fixed(&exchange, &[0])).await?;
        "AwaitingApproval"
    };
    until(deadline, async {
        exchange.finish_send().await.map_err(error)?;
        connection.revocation_handle().closed().await;
        Ok(result)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_pressure_keeps_the_receipt_but_not_the_delivery() {
        let mut saved = SavedNode::fresh([1; 32]);
        let receipt = CompletionReceipt {
            applicant: SigningKey::from_bytes(&[2; 32]).verifying_key(),
            request: [0; 16],
            authorization: Hash::digest(b"grant"),
        };
        saved.approvals.push(Approval {
            applicant: receipt.applicant,
            request: receipt.request,
            authorization: Some(receipt.authorization),
            complete: false,
            code: None,
            rejected: false,
            delivery_phase: Some(2),
        });
        saved.complete_delivery(0, receipt).unwrap();
        saved.complete_delivery(0, receipt).unwrap();
        for i in 1u128..=1024 {
            saved.approvals.push(Approval {
                applicant: receipt.applicant,
                request: i.to_be_bytes(),
                authorization: None,
                complete: false,
                code: None,
                rejected: true,
                delivery_phase: Some(0),
            });
            saved.codes.push(Code {
                token: *Hash::digest(i.to_be_bytes()).as_bytes(),
                origin: receipt.authorization,
                expires: 100,
                limit: None,
                used: 0,
                revoked: true,
                stopped: false,
            });
        }
        let mut new_code = saved.codes[0].clone();
        new_code.token = [0; 32];
        new_code.revoked = false;
        saved.codes.push(new_code);
        saved.trim_admission_results(1).unwrap();
        saved.verify_ledger().unwrap();
        let restored: SavedNode =
            serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(restored.codes.len(), 1024);
        assert_eq!(
            restored.codes[0].token,
            *Hash::digest(2u128.to_be_bytes()).as_bytes()
        );
        assert_eq!(restored.approvals.len(), 1024);
        assert!(restored.approvals.iter().all(|a| a.rejected));
        assert!(restored.completion_receipts == [receipt]);
        assert_eq!(restored.receipt_delivery(receipt).unwrap(), None);
    }

    #[test]
    fn in_progress_requests_and_active_codes_cannot_be_displaced() {
        let mut saved = SavedNode::fresh([1; 32]);
        let applicant = saved.identity();
        for i in 0u128..=1024 {
            saved.approvals.push(Approval {
                applicant,
                request: i.to_be_bytes(),
                authorization: None,
                complete: false,
                code: None,
                rejected: false,
                delivery_phase: Some(0),
            });
            saved.codes.push(Code {
                token: *Hash::digest(i.to_be_bytes()).as_bytes(),
                origin: Hash::digest(b"origin"),
                expires: 100,
                limit: None,
                used: 0,
                revoked: false,
                stopped: false,
            });
        }
        assert!(saved.verify_ledger().is_err());
        assert!(saved.trim_admission_results(1).is_err());
        saved.codes.pop();
        assert!(saved.trim_admission_results(1).is_err());
        saved.approvals.pop();
        saved.verify_ledger().unwrap();
    }
}

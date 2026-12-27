//! IndexedDB and background control adapter for the shared signed service
//! ledger. A successful control reply follows the real snapshot transaction.
use super::*;
use crate::node_backup::ReplacementReceipt;
use crate::notifications::{BrowserNotifications, NodeCounters, Runtime as NotificationRuntime};
use crate::service_policy::{
    GuestExit, GuestInvitation, LocalGuestStatus, RuleTarget, Service, ServiceAccess,
    ServiceAction, ServiceLedger, ServiceRule,
};
use crate::service_protocol::{
    GuestRequest, MemberSync, MemberSyncMembership, MemberSyncMode, ServiceBundle,
    next_member_sync_peer, read_guest, write_guest,
};
use miocube_core::membership_view::ReplacementWork;
use miocube_types::host_ipc::GuestDepartureReceipt;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use tokio::sync::Notify;

const POLICY_WORKERS: usize = 4;

impl SavedNode {
    pub(super) fn declare_clipboard(&self, capable: bool, enabled: bool) -> Result<Self, JsValue> {
        if self.guest.is_some() || self.invitation.is_none() {
            return Ok(self.clone());
        }
        let access = self.service_access()?;
        if !access.member(access.local) {
            return Ok(self.clone());
        }
        if enabled && !capable {
            return Err(error("system clipboard API unavailable"));
        }
        let mut next = self.clone();
        // Startup and network migration both reset local host declarations.
        // Receiving from another member never enables a browser provider.
        for (service, capable, enabled) in [
            (Service::Clipboard, capable, enabled),
            (Service::Notifications, false, false),
        ] {
            if let Some(change) = access.declaration_change(service, capable, enabled) {
                next = next.with_service_action(change)?.0;
            }
        }
        Ok(next)
    }
    pub(super) fn service_bundle(&self) -> ServiceBundle {
        ServiceBundle {
            management: self.records.to_vec(),
            services: self.services.to_vec(),
        }
    }
    pub(super) fn service_access(&self) -> Result<Arc<ServiceAccess>, JsValue> {
        let anchor = self.invitation()?.anchor;
        let auth = self
            .management_view()?
            .unwrap_or_else(|| Arc::new(ManagementAuth::new(anchor)));
        self.services
            .access(&self.records, anchor, self.identity(), &auth)
            .map_err(error)
    }
    pub(super) fn guest_pair(&self, peer: iroh_base::EndpointId, alpn: &[u8]) -> bool {
        let service = match alpn {
            crate::file_transfer::FILE_ALPN => Service::Files,
            crate::clipboard::CLIPBOARD_ALPN => Service::Clipboard,
            crate::forwarding::TCP_ALPN => Service::TcpForward,
            crate::forwarding::UDP_ALPN => Service::UdpForward,
            crate::web::WEB_ALPN => Service::Web,
            crate::terminal::TERMINAL_ALPN => Service::Terminal,
            _ => return false,
        };
        self.service_access().ok().is_some_and(|access| {
            access
                .guest_pairs_for(service)
                .iter()
                .any(|(id, _)| id == peer.as_bytes())
        })
    }
    pub(super) fn local_guest_status(&self) -> Result<Option<LocalGuestStatus>, JsValue> {
        self.guest
            .as_ref()
            .map(|invitation| {
                self.service_access()?
                    .local_guest_status(invitation)
                    .map_err(error)
            })
            .transpose()
    }
    pub(super) fn guest_phase(&self) -> Option<GuestPhase> {
        match self.local_guest_status() {
            Ok(guest) => guest.map(|status| status.phase),
            Err(_) => Some(GuestPhase::Pending),
        }
    }
    fn guest_exit(&self) -> Result<Option<GuestExit>, JsValue> {
        let Some(invitation) = &self.guest else {
            return Ok(None);
        };
        Ok(self.service_access()?.local_guest_exit(invitation.id()))
    }

    fn with_service_record(&self, bytes: Vec<u8>) -> Result<Self, JsValue> {
        let access = self.service_access()?;
        let ledger = access
            .ledger
            .merge(self.invitation()?.anchor, &access.auth, &[bytes])
            .map_err(error)?;
        let mut next = self.clone();
        next.services = ledger.records().to_vec().into();
        next.verify()?;
        Ok(next)
    }
    fn with_service_action(&self, action: ServiceAction) -> Result<(Self, Vec<u8>), JsValue> {
        let access = self.service_access()?;
        let record = access
            .ledger
            .author(
                self.invitation()?.anchor,
                &access.auth,
                &p2panda_core::SigningKey::from_bytes(&self.key),
                action,
            )
            .map_err(error)?;
        Ok((self.with_service_record(record.clone())?, record))
    }
    pub(super) fn with_service_bundle(
        &self,
        incoming: &ServiceBundle,
    ) -> Result<(Self, Option<std::io::Error>), JsValue> {
        let (next, _, policy_error) = self.reconcile_service_bundle(incoming)?;
        Ok((next, policy_error))
    }

    fn reconcile_service_bundle(
        &self,
        incoming: &ServiceBundle,
    ) -> Result<(Self, Option<Arc<ManagementAuth>>, Option<std::io::Error>), JsValue> {
        let identical = self.records.iter().eq(incoming.management.iter());
        if identical
            && self.pending.is_empty()
            && incoming.services.is_empty()
            && !self.records.is_empty()
        {
            return Ok((self.clone(), self.management_view()?, None));
        }
        let anchor = self.invitation()?.anchor;
        let crate::service_protocol::ReconciledHistory {
            management: records,
            pending,
            auth,
            ledger,
            policy_error,
        } = self
            .service_bundle()
            .reconcile_with_pending(anchor, incoming, self.pending.clone())
            .map_err(error)?;
        let mut next = self.clone();
        next.pending = pending;
        if !next.records.iter().eq(records.iter()) {
            next.records = records.into();
            next.records.remember_verified(anchor, auth);
        }
        next.services = ledger.records().to_vec().into();
        let auth = next.verify()?;
        Ok((next, auth, policy_error))
    }

    pub(super) fn member_sync(
        &self,
        members: &[(VerifyingKey, Access)],
        mode: MemberSyncMode,
    ) -> MemberSync {
        if mode == MemberSyncMode::Management {
            return MemberSync::management(self.records.to_vec());
        }
        MemberSync::new(
            ServiceBundle {
                management: self.records.to_vec(),
                services: if mode == MemberSyncMode::Full {
                    self.services.to_vec()
                } else {
                    Vec::new()
                },
            },
            self.device_naming.names.for_members(members),
            mode,
        )
    }

    pub(super) fn with_member_sync(
        &self,
        incoming: MemberSync,
    ) -> Result<(Self, Vec<(VerifyingKey, Access)>, Option<std::io::Error>), JsValue> {
        let (mut next, auth, policy_error) = self.reconcile_service_bundle(&incoming.bundle)?;
        let members = auth.ok_or_else(rejected)?.nodes();
        if policy_error.is_none() && incoming.mode().carries_names() {
            next.device_naming
                .names
                .merge_members(&members, incoming.device_names);
        }
        Ok((next, members, policy_error))
    }
    pub(super) fn declare_files(&self, enabled: bool) -> Result<Self, JsValue> {
        if self.guest.is_some() || self.invitation.is_none() {
            return Ok(self.clone());
        }
        let access = self.service_access()?;
        if !access.member(access.local) {
            return Ok(self.clone());
        }
        let capable = files::capable();
        if enabled && !capable {
            return Err(error("file storage unavailable in this browser"));
        }
        match access.declaration_change(Service::Files, capable, enabled) {
            Some(change) => self.with_service_action(change).map(|(next, _)| next),
            None => Ok(self.clone()),
        }
    }
}

/// The store applies this edit to the snapshot whose version it will commit.
/// Only the reconciled node goes to storage; the exchange reports the deferred
/// policy error after the installed permissions have been enforced.
struct ExchangeHistory<'a> {
    incoming: &'a ServiceBundle,
    policy_error: &'a mut Option<std::io::Error>,
}

impl ExchangeHistory<'_> {
    fn merge(self, saved: &SavedNode) -> Result<SavedNode, JsValue> {
        let (next, policy_error) = saved.with_service_bundle(self.incoming)?;
        *self.policy_error = policy_error;
        Ok(next)
    }
}

async fn apply_exchange_history(
    incoming: &ServiceBundle,
    commit: impl AsyncFnOnce(ExchangeHistory<'_>) -> Result<(), JsValue>,
    enforce_access: impl FnOnce(),
) -> Result<(), JsValue> {
    let mut policy_error = None;
    commit(ExchangeHistory {
        incoming,
        policy_error: &mut policy_error,
    })
    .await?;
    enforce_access();
    if let Some(policy_error) = policy_error {
        return Err(error(policy_error));
    }
    Ok(())
}

impl BrowserNetwork {
    pub(super) async fn apply_exchange_history(
        &mut self,
        incoming: &ServiceBundle,
    ) -> Result<(), JsValue> {
        let files = self.files.current();
        self.refresh_service_snapshot().await?;
        apply_exchange_history(
            incoming,
            async |history| {
                let next = history.merge(&self.saved)?;
                self.commit(next).await
            },
            || files.enforce_access(),
        )
        .await
    }
}

impl BrowserGate {
    pub(super) async fn apply_exchange_history(
        &self,
        incoming: &ServiceBundle,
        files: &Rc<files::BrowserFiles>,
    ) -> Result<(), JsValue> {
        let files = files.current();
        apply_exchange_history(
            incoming,
            async |history| {
                self.update_saved(|saved| {
                    *saved = history.merge(saved)?;
                    Ok(())
                })
                .await
            },
            || files.enforce_access(),
        )
        .await
    }
}

#[derive(Clone)]
struct MemberSyncAdmission {
    anchor: NetworkAnchor,
    generation: u64,
    secret: [u8; 32],
    membership: MemberSyncMembership,
}

impl MemberSyncAdmission {
    fn capture(
        saved: &SavedNode,
        auth: &ManagementAuth,
        connection: &Connection,
    ) -> Result<Self, JsValue> {
        Ok(Self {
            anchor: saved.invitation()?.anchor,
            generation: saved.generation,
            secret: saved.secret.ok_or_else(rejected)?,
            membership: MemberSyncMembership::capture(
                auth,
                saved.identity(),
                connection.remote_id(),
            )
            .ok_or_else(rejected)?,
        })
    }

    fn is_current(&self, saved: &SavedNode, connection: &Connection) -> Result<bool, JsValue> {
        Ok(saved.generation == self.generation
            && saved.secret == Some(self.secret)
            && saved.invitation()?.anchor == self.anchor
            && BrowserGate::permits(saved, connection.remote_id(), connection.alpn())
            && saved
                .management_view()?
                .is_some_and(|auth| self.membership.is_current(&auth, saved.identity())))
    }
}

async fn retain_member_page(
    gate: &BrowserGate,
    files: &Rc<files::NetworkFiles>,
    admitted: &MemberSyncAdmission,
    connection: &Connection,
    cancel: &tokio_util::sync::CancellationToken,
    records: crate::service_protocol::ManagementRecords,
) -> std::io::Result<()> {
    retain_checked_page(gate, files, admitted, connection, cancel, records, None).await
}

async fn retain_checked_page(
    gate: &BrowserGate,
    files: &Rc<files::NetworkFiles>,
    admitted: &MemberSyncAdmission,
    connection: &Connection,
    cancel: &tokio_util::sync::CancellationToken,
    records: crate::service_protocol::ManagementRecords,
    expected: Option<Arc<ManagementAuth>>,
) -> std::io::Result<()> {
    let gate = gate.clone();
    let files = files.clone();
    let admitted = admitted.clone();
    let connection = connection.clone();
    let cancel = cancel.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    // Started IndexedDB commits retain their runtime publication even if the
    // caller's network deadline expires while awaiting this page.
    wasm_bindgen_futures::spawn_local(async move {
        let result = gate
            .update_history(|saved| {
                if cancel.is_cancelled()
                    || connection.close_reason().is_some()
                    || !admitted.is_current(saved, &connection)?
                    || (expected.is_some()
                        && !Arc::ptr_eq(
                            expected.as_ref().unwrap(),
                            &saved.management_view()?.ok_or_else(rejected)?,
                        ))
                {
                    return Err(rejected());
                }
                *saved = saved.merge_records(records)?;
                Ok(())
            })
            .await;
        files.enforce_access();
        let _ = send.send(result.map_err(|value| {
            std::io::Error::other(
                value
                    .as_string()
                    .unwrap_or_else(|| "member page commit failed".into()),
            )
        }));
    });
    receive
        .await
        .map_err(|_| std::io::Error::other("member page commit ended"))?
}

async fn member_sync_wire<T>(
    deadline: n0_future::time::Instant,
    work: impl std::future::Future<Output = Result<T, JsValue>>,
) -> Result<T, JsValue> {
    n0_future::time::timeout(
        deadline.saturating_duration_since(n0_future::time::Instant::now()),
        work,
    )
    .await
    .map_err(|_| error("member synchronization timed out"))?
}

pub(super) struct BrowserServices {
    replacement: tokio::sync::Mutex<()>,
    notification_counters: Rc<NodeCounters>,
    notifications: RefCell<std::rc::Weak<NotificationRuntime>>,
    cancel: tokio_util::sync::CancellationToken,
    connections: RefCell<Vec<iroh::endpoint::WeakControlConnection>>,
    running: Cell<usize>,
    joined: Notify,
}
pub(super) struct ServiceOwner(pub Rc<BrowserServices>);
impl Drop for ServiceOwner {
    fn drop(&mut self) {
        self.0.stop();
    }
}
struct Running(Rc<BrowserServices>);
impl Running {
    fn new(service: &Rc<BrowserServices>) -> Self {
        service.running.set(service.running.get() + 1);
        Self(service.clone())
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.set(self.0.running.get() - 1);
        self.0.joined.notify_waiters();
    }
}
impl BrowserServices {
    pub fn start(
        endpoint: RestrictedEndpoint,
        gate: BrowserGate,
        incoming: Rc<incoming::IncomingDispatcher>,
        files: Rc<files::BrowserFiles>,
        budget: Duration,
    ) -> Rc<Self> {
        let service = Rc::new(Self {
            replacement: Default::default(),
            notification_counters: Default::default(),
            notifications: Default::default(),
            cancel: incoming.service_stop_token(),
            connections: Default::default(),
            running: Cell::new(0),
            joined: Notify::new(),
        });
        // An admitted background exchange can occupy one receiver while an
        // explicit sync arrives. Keep multiple bounded policy receivers.
        let policy = std::iter::repeat_n(crate::service_policy::POLICY_ALPN, POLICY_WORKERS);
        // A reload can leave its old paged delivery awaiting an ACK until that
        // connection retires. Keep one bounded receiver available for its retry.
        let guests = std::iter::repeat_n(crate::service_policy::GUEST_ALPN, 2);
        for alpn in policy.chain(guests).chain([
            crate::device_operation::DEVICE_ALPN,
            crate::device_operation::DEVICE_RESULT_ALPN,
            DEPARTURE_ALPN,
            REMOVAL_ALPN,
            crate::credential_custody::CUSTODY_ALPN,
            device_recovery::RECOVERY_ALPN,
        ]) {
            let owner = Running::new(&service);
            let endpoint = endpoint.clone();
            let gate = gate.clone();
            let incoming = incoming.clone();
            let files = files.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let service = owner.0.clone();
                let _owner = owner;
                while let Ok((accepting, deadline)) = incoming
                    .receive_service(alpn, budget, &service.cancel)
                    .await
                {
                    if matches!(
                        alpn,
                        crate::service_policy::GUEST_ALPN
                            | crate::device_operation::DEVICE_RESULT_ALPN
                            | DEPARTURE_ALPN
                            | REMOVAL_ALPN
                            | device_recovery::RECOVERY_ALPN
                    ) {
                        if let Ok(Ok(control)) = n0_future::time::timeout(
                            deadline.saturating_duration_since(n0_future::time::Instant::now()),
                            accepting.into_control(),
                        )
                        .await
                        {
                            let control = Arc::new(control).retain_control();
                            service
                                .connections
                                .borrow_mut()
                                .push(control.revocation_handle());
                            let _close = RequestConnection(Some(control.clone()));
                            if alpn == crate::device_operation::DEVICE_RESULT_ALPN {
                                let _ = device_management::serve_result(&control, &gate).await;
                            } else if alpn == DEPARTURE_ALPN {
                                let _ = device_management::serve_departure(
                                    &control, &gate, &files, deadline,
                                )
                                .await;
                            } else if alpn == REMOVAL_ALPN {
                                let _ = device_management::serve_removal_notice(
                                    &control, &gate, deadline,
                                )
                                .await;
                            } else if alpn == device_recovery::RECOVERY_ALPN {
                                let _ =
                                    device_recovery::serve_recovery(&control, &gate, &files).await;
                            } else {
                                let _ =
                                    service.serve_guest(&control, &gate, &files, deadline).await;
                            }
                        }
                    } else {
                        use crate::connection_coordinator::{AttemptContext, SessionPurpose};
                        let attempt = AttemptContext::new(deadline, service.cancel.clone());
                        let coordinator =
                            crate::connection_coordinator::ConnectionCoordinator::new_restricted(
                                endpoint.clone(),
                                crate::connection_coordinator::MemberPathAdapter::capabilities(
                                    &gate,
                                    crate::connection_coordinator::AttemptRole::Responder,
                                )
                                .permitted,
                                vec![],
                            );
                        if let Ok(connection) = coordinator
                            .accept_accepting(accepting, SessionPurpose::MemberBusiness, attempt)
                            .await
                        {
                            service
                                .connections
                                .borrow_mut()
                                .push(connection.revocation_handle());
                            let _close = RequestConnection(Some(connection.clone()));
                            if alpn == crate::device_operation::DEVICE_ALPN {
                                let _ = device_management::serve_device(&connection, &gate, &files)
                                    .await;
                            } else if alpn == crate::credential_custody::CUSTODY_ALPN {
                                let _ =
                                    device_custody::serve_custody(&connection, &gate, &files).await;
                            } else {
                                let _ = service
                                    .serve_policy(&connection, &gate, &files, deadline)
                                    .await;
                            }
                        }
                    }
                    service
                        .connections
                        .borrow_mut()
                        .retain(|connection| connection.is_open());
                }
            });
        }
        let owner = Running::new(&service);
        wasm_bindgen_futures::spawn_local(async move {
            let service = owner.0.clone();
            let _owner = owner;
            let mut changes = gate.subscribe();
            loop {
                changes.borrow_and_update();
                let now = crate::service_policy::now();
                let next = gate.service_snapshot().ok().and_then(|saved| {
                    let grant = saved
                        .service_access()
                        .ok()
                        .and_then(|access| access.ledger.next_guest_expiry(now));
                    let invitation = saved
                        .local_guest_status()
                        .ok()
                        .flatten()
                        .map(|status| status.scope.expires)
                        .filter(|&at| at > now);
                    grant.into_iter().chain(invitation).min()
                });
                // Keep wall-clock corrections prompt only while a signed
                // deadline is outstanding. No per-second projection or scan.
                let expiry = async {
                    let Some(at) = next else {
                        return std::future::pending::<()>().await;
                    };
                    while crate::service_policy::now() < at {
                        n0_future::time::sleep(Duration::from_secs(1)).await;
                    }
                };
                tokio::select! {
                    biased;
                    _ = service.cancel.cancelled() => break,
                    result = changes.changed() => {
                        if result.is_err() { break; }
                    }
                    _ = expiry => (),
                }
                gate.refresh();
                files.enforce_access();
                if let Some(feed) = service.notifications.borrow().upgrade() {
                    feed.enforce_access();
                }
            }
        });
        service
    }

    pub(super) fn start_member_sync(self: &Rc<Self>, network: &BrowserNetwork) {
        use crate::connection_coordinator::AttemptContext;
        use n0_future::time::{Instant, sleep};

        let owner = Running::new(self);
        let gate = network.gate.clone();
        let files = network.files.clone();
        let coordinator = network.connection_coordinator();
        let endpoint = network.endpoint.clone();
        let receipt_ready = network.admission.receipt_ready.clone();
        let policy = network
            .saved
            .resources
            .as_ref()
            .map(|resources| resources.maintenance.clone())
            .unwrap_or_default();
        let interval = Duration::from_millis(policy.exploration_interval_ms);
        let budget = Duration::from_millis(policy.contact_timeout_ms);
        let retry_delay = Duration::from_millis(policy.path_retry_base_ms);
        wasm_bindgen_futures::spawn_local(async move {
            let service = &owner.0;
            let mut last = None;
            let mut retry_at = std::collections::BTreeMap::new();
            let mut check_removal = std::collections::BTreeSet::new();
            while !service.cancel.is_cancelled() {
                let now = Instant::now();
                let next = now + interval;
                retry_at.retain(|_, due| *due > now);
                let mut peer = None;
                let attempt = async {
                    let saved = gate.service_snapshot()?;
                    let stage = saved.stage();
                    if stage == "RestoringAuthorization" {
                        let Some(work) = saved.replacement_work()? else {
                            return Ok(());
                        };
                        let contact = match work {
                            ReplacementWork::CheckMembers(members) => next_member_sync_peer(
                                members
                                    .into_iter()
                                    .filter_map(|id| {
                                        iroh_base::EndpointId::from_bytes(id.as_bytes()).ok()
                                    })
                                    .filter(|id| !retry_at.contains_key(id)),
                                last,
                            ),
                            ReplacementWork::RedeemGuest => saved
                                .guest
                                .as_ref()
                                .map(|g| g.issuer.id)
                                .filter(|id| !retry_at.contains_key(id)),
                        };
                        if let Some(target) = contact {
                            peer = Some(target);
                            last = peer;
                            service
                                .complete_replacement(
                                    &endpoint,
                                    &coordinator,
                                    &gate,
                                    &files,
                                    Some(target),
                                    budget,
                                )
                                .await?;
                            receipt_ready.notify_one();
                        }
                        return Ok(());
                    }
                    if !matches!(stage, "Complete" | "Removed") {
                        return Ok(());
                    }
                    let auth = saved.management_view()?.ok_or_else(rejected)?;
                    check_removal.retain(|peer: &iroh_base::EndpointId| {
                        auth.nodes()
                            .iter()
                            .any(|(id, _)| id.as_bytes() == peer.as_bytes())
                    });
                    let departure = if stage == "Removed" {
                        let Some(entry) =
                            saved.operations.pending_departure(saved.identity(), &auth)
                        else {
                            return Ok(());
                        };
                        Some(crate::device_protocol::DepartureDelivery::new(entry).map_err(error)?)
                    } else {
                        None
                    };
                    let peers = auth
                        .nodes()
                        .into_iter()
                        .filter(|(id, _)| *id != saved.identity())
                        .filter_map(|(id, _)| iroh_base::EndpointId::from_bytes(id.as_bytes()).ok())
                        .filter(|id| !retry_at.contains_key(id));
                    let Some(target) = next_member_sync_peer(peers, last) else {
                        return Ok(());
                    };
                    peer = Some(target);
                    last = peer;
                    let address = saved.address_for(target)?;
                    let deadline = Instant::now() + budget;
                    if let Some(delivery) = departure {
                        let wire = member_sync_wire(deadline, async {
                            let options = iroh::endpoint::ConnectOptions::new()
                                .with_caller_deadline(deadline);
                            let control = endpoint
                                .connect_control_with_opts(address, DEPARTURE_ALPN, options)
                                .await
                                .map_err(error)?
                                .await
                                .map_err(error)?;
                            let control = Arc::new(control).retain_control();
                            let _close = RequestConnection(Some(control.clone()));
                            delivery.send(&control).await.map_err(error)
                        });
                        let record = tokio::select! {
                            biased;
                            _ = service.cancel.cancelled() => return Ok(()),
                            record = wire => record?,
                        };
                        return gate
                            .update_saved(|current| {
                                let recipient =
                                    VerifyingKey::from_bytes(target.as_bytes()).map_err(error)?;
                                current
                                    .operations
                                    .confirm_departure_delivery(
                                        saved.identity(),
                                        delivery.approval.operation.id,
                                        record,
                                        recipient,
                                    )
                                    .map_err(error)
                            })
                            .await;
                    }
                    if check_removal.remove(&target) {
                        service
                            .receive_removal_notice(&endpoint, address, &gate, &files, deadline)
                            .await?;
                        return Ok(());
                    }
                    check_removal.insert(target);
                    let connection = coordinator
                        .connect_alpn(
                            address,
                            crate::service_policy::POLICY_ALPN,
                            AttemptContext::new(deadline, service.cancel.clone()),
                        )
                        .await
                        .map_err(error)?;
                    let _close = RequestConnection(Some(connection.clone()));
                    service
                        .sync_member(&connection, &gate, &files, MemberSyncMode::Names, deadline)
                        .await?;
                    check_removal.remove(&target);
                    Ok(())
                };
                if attempt.await.is_err()
                    && let Some(peer) = peer
                {
                    retry_at.insert(peer, Instant::now() + retry_delay);
                }
                tokio::select! {
                    biased;
                    _ = service.cancel.cancelled() => break,
                    _ = sleep(next.saturating_duration_since(Instant::now())) => {}
                }
            }
        });
    }

    async fn receive_removal_notice(
        &self,
        endpoint: &RestrictedEndpoint,
        address: EndpointAddr,
        gate: &BrowserGate,
        files: &Rc<files::BrowserFiles>,
        deadline: n0_future::time::Instant,
    ) -> Result<bool, JsValue> {
        let files = files.current();
        use crate::device_protocol::RemovalNotice;
        use iroh::endpoint::{ConnectWithOptsError, ConnectingError};
        use n0_future::time::{Instant, timeout};

        let saved = gate.service_snapshot()?;
        if !BrowserGate::permits(&saved, address.id, REMOVAL_ALPN) {
            return Err(error(
                "current membership required to request a removal notice",
            ));
        }
        let holder = VerifyingKey::from_bytes(address.id.as_bytes()).map_err(error)?;
        let grant = saved.authorization.ok_or_else(rejected)?;
        let unreachable = || error("removal notice peer temporarily unreachable");
        let wire = timeout(deadline.saturating_duration_since(Instant::now()), async {
            let options = iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline);
            let control = endpoint
                .connect_control_with_opts(address, REMOVAL_ALPN, options)
                .await
                .map_err(|cause| match cause {
                    ConnectWithOptsError::AttemptTimedOut { .. } => unreachable(),
                    _ => error(cause),
                })?
                .await
                .map_err(|cause| match cause {
                    ConnectingError::AttemptTimedOut { .. } => unreachable(),
                    _ => error(cause),
                })?;
            let control = Arc::new(control).retain_control();
            let _close = RequestConnection(Some(control.clone()));
            let request = grant.as_bytes()[..16].try_into().unwrap();
            RemovalNotice::request(
                &control,
                saved.invitation()?.anchor,
                grant,
                saved.decision_page(holder, 1, Some(request)),
                |page| gate.save_decision_page(page),
            )
            .await
            .map_err(error)
        });
        let notice = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(error("browser node disconnected")),
            result = wire => result.map_err(|_| unreachable())??,
        };
        let Some(notice) = notice else {
            return Ok(false);
        };
        let removed = gate
            .update_saved_owned(move |saved| {
                if saved.authorization != Some(grant) {
                    return Ok(false);
                }
                if saved.stage() == "Removed" {
                    return Ok(true);
                }
                if saved.stage() != "Complete" {
                    return Ok(false);
                }
                let auth = saved.management_view()?.ok_or_else(rejected)?;
                let management = notice
                    .verify(&auth, grant, saved.identity(), holder)
                    .map_err(error)?;
                let decision = Hash::digest(&management.last().ok_or_else(rejected)?.0);
                let (mut next, policy_error) = saved.with_service_bundle(&ServiceBundle {
                    management,
                    services: Vec::new(),
                })?;
                next.clear_decision_page(holder, 1, decision);
                if let Some(policy_error) = policy_error {
                    return Err(error(policy_error));
                }
                *saved = next;
                Ok(true)
            })
            .await?;
        files.enforce_access();
        Ok(removed)
    }

    async fn refresh_local_declarations(
        &self,
        gate: &BrowserGate,
        files: &files::NetworkFiles,
    ) -> Result<bool, JsValue> {
        if !gate
            .service_snapshot()?
            .service_access()?
            .has_stale_local_declarations()
        {
            return Ok(false);
        }
        let files_capable = files::capable();
        gate.update_saved(|saved| {
            if files.retired() {
                return Err(rejected());
            }
            let declarations = [
                (
                    Service::Files,
                    files_capable,
                    files_capable && files.enabled(),
                ),
                (Service::Clipboard, false, false),
                (Service::Notifications, false, false),
            ];
            let mut refreshed = false;
            if saved.stage() == "Complete" {
                let access = saved.service_access()?;
                for (service, capable, enabled) in declarations {
                    if let Some(change) = access.refresh_declaration(service, capable, enabled) {
                        *saved = saved.with_service_action(change)?.0;
                        refreshed = true;
                    }
                }
            }
            Ok(refreshed)
        })
        .await
    }

    /// Symmetric opt-in for an authenticated management-only stream. Do
    /// not probe the legacy policy stream with an unsolicited revision.
    pub(super) async fn sync_management_revision(
        &self,
        connection: &Connection,
        gate: &BrowserGate,
        files: &Rc<files::BrowserFiles>,
        stream: &mut crate::data_stream::DataStream,
        initiator: bool,
        deadline: n0_future::time::Instant,
    ) -> Result<(), JsValue> {
        let scope = files.current();
        let saved = gate.qualified_snapshot(connection).await?;
        let base = saved.management_view()?.ok_or_else(rejected)?;
        let admitted = MemberSyncAdmission::capture(&saved, &base, connection)?;
        let exchange = async {
            let hit = MemberSync::management_matches(stream, &base)
                .await
                .map_err(error)?;
            let current = gate.qualified_snapshot(connection).await?;
            let auth = current.management_view()?.ok_or_else(rejected)?;
            if !Arc::ptr_eq(&auth, &base) || !admitted.is_current(&current, connection)? {
                return Err(rejected());
            }
            if hit {
                gate.refresh();
                return Ok(());
            }
            if initiator {
                MemberSync::write_management(stream, &saved.records)
                    .await
                    .map_err(error)?;
            }
            let delta = MemberSync::read_delta(stream, base, |page| {
                retain_member_page(gate, &scope, &admitted, connection, &self.cancel, page)
            })
            .await
            .map_err(error)?;
            if delta.sync.mode() != MemberSyncMode::Management {
                return Err(rejected());
            }
            // Paged additions were committed before their ACK. Never apply
            // an unpaged extension over an independently changed authority.
            let current = gate.qualified_snapshot(connection).await?;
            let auth = current.management_view()?.ok_or_else(rejected)?;
            if !admitted.is_current(&current, connection)? {
                return Err(rejected());
            }
            if delta.matches_base(&auth) {
                if !delta.sync.bundle.management.is_empty() {
                    retain_checked_page(
                        gate,
                        &scope,
                        &admitted,
                        connection,
                        &self.cancel,
                        delta.sync.bundle.management,
                        Some(auth),
                    )
                    .await
                    .map_err(error)?;
                }
            } else if !delta
                .sync
                .bundle
                .management
                .iter()
                .all(|(header, _)| auth.contains_operation(Hash::digest(header)))
            {
                return Err(rejected());
            }
            if !initiator {
                let current = gate.qualified_snapshot(connection).await?;
                if !admitted.is_current(&current, connection)? {
                    return Err(rejected());
                }
                MemberSync::write_management(stream, &current.records)
                    .await
                    .map_err(error)?;
            }
            Ok(())
        };
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(rejected()),
            result = member_sync_wire(deadline, exchange) => result,
        };
        scope.enforce_access();
        result
    }

    async fn serve_policy(
        &self,
        connection: &Connection,
        gate: &BrowserGate,
        files: &Rc<files::BrowserFiles>,
        deadline: n0_future::time::Instant,
    ) -> Result<(), JsValue> {
        let scope = files.current();
        let admitted = {
            let saved = gate.qualified_snapshot(connection).await?;
            let auth = saved.management_view()?.ok_or_else(rejected)?;
            MemberSyncAdmission::capture(&saved, &auth, connection)?
        };
        let anchor = gate.service_snapshot()?.invitation()?.anchor;
        let (local, known) = {
            let saved = gate.service_snapshot()?;
            (
                saved.records.to_vec(),
                saved.management_view()?.ok_or_else(rejected)?,
            )
        };
        let (mut stream, incoming) = member_sync_wire(deadline, async {
            let mut stream = crate::data_stream::DataStream::accept(connection)
                .await
                .map_err(error)?;
            let incoming = MemberSync::read_resuming(
                &mut stream,
                anchor,
                local,
                known.as_ref().clone(),
                |page| retain_member_page(gate, &scope, &admitted, connection, &self.cancel, page),
            )
            .await
            .map_err(error)?;
            Ok((stream, incoming))
        })
        .await?;
        let mode = incoming.mode();
        let (mut response, policy_error) = gate
            .update_saved(|saved| {
                if self.cancel.is_cancelled() || !admitted.is_current(saved, connection)? {
                    return Err(rejected());
                }
                let (next, members, policy_error) = saved.with_member_sync(incoming)?;
                let response = next.member_sync(&members, mode);
                *saved = next;
                Ok((response, policy_error))
            })
            .await?;
        scope.enforce_access();
        if let Some(policy_error) = policy_error {
            return Err(error(policy_error));
        }
        if mode == MemberSyncMode::Full && self.refresh_local_declarations(gate, &scope).await? {
            let saved = gate.qualified_snapshot(connection).await?;
            let auth = saved.management_view()?.ok_or_else(rejected)?;
            response = saved.member_sync(&auth.nodes(), mode);
        }
        member_sync_wire(deadline, async {
            response.write_resuming(&mut stream).await.map_err(error)?;
            stream.finish().map_err(error)
        })
        .await?;
        let _ = n0_future::time::timeout(Duration::from_secs(5), connection.closed()).await;
        Ok(())
    }

    async fn sync_member(
        &self,
        connection: &Connection,
        gate: &BrowserGate,
        files: &Rc<files::BrowserFiles>,
        mode: MemberSyncMode,
        deadline: n0_future::time::Instant,
    ) -> Result<(), JsValue> {
        let scope = files.current();
        if mode == MemberSyncMode::Full {
            self.refresh_local_declarations(gate, &scope).await?;
        }
        let (snapshot, admitted, known) = {
            let saved = gate.qualified_snapshot(connection).await?;
            let auth = saved.management_view()?.ok_or_else(rejected)?;
            (
                if mode == MemberSyncMode::Management {
                    MemberSync::management(saved.records.to_vec())
                } else {
                    saved.member_sync(&auth.nodes(), mode)
                },
                MemberSyncAdmission::capture(&saved, &auth, connection)?,
                auth,
            )
        };
        let anchor = gate.service_snapshot()?.invitation()?.anchor;
        let transfer = member_sync_wire(deadline, async {
            snapshot
                .exchange_resuming(connection, anchor, known.as_ref().clone(), |page| {
                    retain_member_page(gate, &scope, &admitted, connection, &self.cancel, page)
                })
                .await
                .map_err(error)
        });
        let incoming = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(rejected()),
            incoming = transfer => incoming?,
        };
        let policy_error = gate
            .update_saved(|saved| {
                if self.cancel.is_cancelled() || !admitted.is_current(saved, connection)? {
                    return Err(rejected());
                }
                let (next, _, policy_error) = saved.with_member_sync(incoming)?;
                *saved = next;
                Ok(policy_error)
            })
            .await?;
        scope.enforce_access();
        if let Some(policy_error) = policy_error {
            return Err(error(policy_error));
        }
        Ok(())
    }

    pub(super) async fn complete_replacement(
        &self,
        endpoint: &RestrictedEndpoint,
        coordinator: &crate::connection_coordinator::ConnectionCoordinator,
        gate: &BrowserGate,
        files: &Rc<files::BrowserFiles>,
        contact: Option<iroh_base::EndpointId>,
        budget: Duration,
    ) -> Result<serde_json::Value, JsValue> {
        let _operation = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(rejected()),
            lock = self.replacement.lock() => lock,
        };
        let saved = gate.installed().await?;
        let restored = saved
            .restored
            .as_ref()
            .ok_or_else(|| error("not a restored replacement"))?;
        if let Some(receipt) = &restored.receipt {
            return Ok(
                serde_json::json!({"ready":matches!(saved.stage(),"Complete"|"GuestActive"),"receipt":receipt,"reused":true}),
            );
        }
        let deadline = n0_future::time::Instant::now() + budget;
        let membership = match saved.replacement_work()? {
            Some(ReplacementWork::CheckMembers(members)) => {
                let target = contact
                    .filter(|target| members.iter().any(|id| id.as_bytes() == target.as_bytes()))
                    .ok_or_else(|| error("no current member to verify this replacement"))?;
                let auth = saved.management_view()?.ok_or_else(rejected)?;
                let membership = MemberSyncMembership::capture(&auth, saved.identity(), target)
                    .ok_or_else(rejected)?;
                let connection = coordinator
                    .connect_alpn(
                        saved.address_for(target)?,
                        crate::service_policy::POLICY_ALPN,
                        crate::connection_coordinator::AttemptContext::new(
                            deadline,
                            self.cancel.clone(),
                        ),
                    )
                    .await
                    .map_err(error)?;
                let _close = RequestConnection(Some(connection.clone()));
                self.sync_member(&connection, gate, files, MemberSyncMode::Full, deadline)
                    .await?;
                Some(membership)
            }
            Some(ReplacementWork::RedeemGuest) => {
                let invitation = saved.guest.clone().ok_or_else(rejected)?;
                self.redeem_guest_invitation(endpoint, gate, files, invitation, deadline)
                    .await?;
                None
            }
            None => return Err(error("restored authorization is no longer eligible")),
        };
        let package = restored.package.id;
        let destination = restored.destination;
        let guest = saved.guest.as_ref().map(GuestInvitation::id);
        let cancel = self.cancel.clone();
        gate.update_saved_owned(move |current| {
            let auth = current.management_view()?.ok_or_else(rejected)?;
            let state = current.restored.as_ref().ok_or_else(rejected)?;
            if cancel.is_cancelled() || state.package.id != package || state.destination != destination {
                return Err(rejected());
            }
            if let Some(receipt) = &state.receipt {
                return Ok(serde_json::json!({"ready":matches!(current.stage(),"Complete"|"GuestActive"),"receipt":receipt,"reused":true}));
            }
            let authorized = match membership {
                Some(membership) => current.replacement_work()?.is_some()
                    && membership.is_current(&auth, current.identity()),
                None => current.local_guest_status()?.is_some_and(|status|
                    Some(status.scope.invitation) == guest && status.phase == GuestPhase::Active),
            };
            if !authorized {
                return Err(error("restored authorization is no longer valid"));
            }
            let receipt = ReplacementReceipt::sign(
                state.package.clone(), state.destination, auth.tips(),
                &SigningKey::from_bytes(&current.key),
            ).map_err(error)?;
            current.restored.as_mut().unwrap().receipt = Some(receipt.clone());
            Ok(serde_json::json!({"ready":matches!(current.stage(),"Complete"|"GuestActive"),"receipt":receipt,"reused":false,
                "scope":"verified and saved from this contact; no global latest-state or physical single-instance claim"}))
        }).await
    }

    async fn redeem_guest_invitation(
        &self,
        endpoint: &RestrictedEndpoint,
        gate: &BrowserGate,
        files: &Rc<files::BrowserFiles>,
        invitation: GuestInvitation,
        deadline: n0_future::time::Instant,
    ) -> Result<(), JsValue> {
        let files = files.current();
        let id = invitation.id();
        let checkpoint = gate.service_snapshot()?.admission_history.clone();
        let cancel = self.cancel.clone();
        let wire = member_sync_wire(deadline, async {
            let connection = connect_guest(endpoint, gate, invitation.issuer.id, deadline).await?;
            let _close = RequestConnection(Some(connection.clone()));
            let exchange = connection.open_control_exchange().await.map_err(error)?;
            write_guest(
                &exchange,
                &GuestRequest::Redeem {
                    invitation: id,
                    token: invitation.token,
                },
            )
            .await
            .map_err(error)?;
            let incoming = ServiceBundle::read_guest_history(
                &exchange,
                &invitation,
                checkpoint,
                |checkpoint| {
                    let gate = gate.clone();
                    let cancel = cancel.clone();
                    async move {
                        gate.update_saved_owned(move |saved| {
                            if cancel.is_cancelled()
                                || saved.guest.as_ref().map(GuestInvitation::id) != Some(id)
                            {
                                return Err(rejected());
                            }
                            saved.admission_history = Some(checkpoint);
                            Ok(())
                        })
                        .await
                        .map_err(|cause| std::io::Error::other(format!("{cause:?}")))
                    }
                },
            )
            .await
            .map_err(error)?;
            exchange.finish_send().await.map_err(error)?;
            Ok(incoming)
        });
        let incoming = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(rejected()),
            incoming = wire => incoming?,
        };
        let policy_error = gate
            .update_saved_owned(move |saved| {
                if cancel.is_cancelled()
                    || saved.guest.as_ref().map(GuestInvitation::id) != Some(id)
                {
                    return Err(rejected());
                }
                let (mut next, policy_error) = saved.with_service_bundle(&incoming)?;
                if next
                    .admission_history
                    .as_ref()
                    .is_some_and(|checkpoint| checkpoint.authorization == id)
                {
                    next.admission_history = None;
                }
                *saved = next;
                Ok(policy_error)
            })
            .await?;
        files.enforce_access();
        if let Some(policy_error) = policy_error {
            return Err(error(policy_error));
        }
        if !gate
            .service_snapshot()?
            .local_guest_status()?
            .is_some_and(|status| {
                status.scope.invitation == id && status.phase == GuestPhase::Active
            })
        {
            return Err(rejected());
        }
        Ok(())
    }

    async fn serve_guest(
        &self,
        connection: &crate::control_protocol::ControlOwner,
        gate: &BrowserGate,
        files: &Rc<files::BrowserFiles>,
        deadline: n0_future::time::Instant,
    ) -> Result<(), JsValue> {
        let files = files.current();
        let remaining = || deadline.saturating_duration_since(n0_future::time::Instant::now());
        let (exchange, request): (_, GuestRequest) = n0_future::time::timeout(remaining(), async {
            let exchange = connection.accept_control_exchange().await.map_err(error)?;
            let request = n0_future::time::timeout(Duration::from_secs(60), read_guest(&exchange))
                .await
                .map_err(error)?
                .map_err(error)?;
            Ok::<_, JsValue>((exchange, request))
        })
        .await
        .map_err(|_| error("guest request timed out"))??;
        let redeem = match &request {
            GuestRequest::Redeem { invitation, .. } => Some(*invitation),
            GuestRequest::End { .. } => None,
        };
        let (saved, mut write) = n0_future::time::timeout(remaining(), gate.write_node())
            .await
            .map_err(|_| error("guest request timed out"))??;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
        let next = match request {
            GuestRequest::Redeem { invitation, token } => {
                let access = saved.service_access()?;
                let guest = access
                    .ledger
                    .guests()
                    .into_iter()
                    .find(|g| g.invitation == invitation)
                    .ok_or_else(rejected)?;
                if guest.issuer != saved.identity() {
                    return Err(rejected());
                }
                if access
                    .ledger
                    .redeem(
                        invitation,
                        &token,
                        peer,
                        &access.auth,
                        crate::service_policy::now(),
                    )
                    .map_err(error)?
                {
                    saved
                        .with_service_action(ServiceAction::BindGuest {
                            invitation,
                            guest: peer,
                        })?
                        .0
                } else {
                    saved.clone()
                }
            }
            GuestRequest::End { record } => {
                if !ServiceLedger::is_guest_end(&record, peer) {
                    return Err(rejected());
                }
                saved.with_service_record(record)?
            }
        };
        if self.cancel.is_cancelled() {
            return Err(rejected());
        }
        if remaining().is_zero() {
            return Err(error("guest request timed out"));
        }
        // A network deadline must not drop an IndexedDB commit after it starts.
        write.commit(&next).await?;
        drop(write);
        files.enforce_access();
        n0_future::time::timeout(remaining(), async {
            if let Some(invitation) = redeem {
                next.service_bundle()
                    .send_guest_history(&exchange, invitation)
                    .await
                    .map_err(error)?;
            } else {
                write_guest(&exchange, &serde_json::json!({"saved_locally":true}))
                    .await
                    .map_err(error)?;
            }
            exchange.finish_send().await.map_err(error)?;
            let _ = n0_future::time::timeout(
                Duration::from_secs(5),
                connection.revocation_handle().closed(),
            )
            .await;
            Ok(())
        })
        .await
        .map_err(|_| error("guest response timed out"))?
    }
    fn stop(&self) {
        if let Some(feed) = self.notifications.borrow().upgrade() {
            feed.detach();
        }
        self.cancel.cancel();
        for connection in self.connections.borrow().iter() {
            connection.close(0u32.into(), b"service host stopped");
        }
    }
    pub async fn close(&self) {
        self.stop();
        while self.running.get() != 0 {
            let done = self.joined.notified();
            if self.running.get() == 0 {
                break;
            }
            done.await;
        }
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// Independent of the node borrow: pagehide can suspend even during an
    /// exclusive SDK operation. Callback: (private command JSON or null, opaque popup tag).
    pub fn notification_feed(
        &self,
        callback: js_sys::Function,
    ) -> Result<BrowserNotifications, JsValue> {
        self.require_device_ready()?;
        let saved = self.gate.service_snapshot()?;
        if self.services.cancel.is_cancelled()
            || saved.guest.is_some()
            || saved.stage() != "Complete"
        {
            return Err(rejected());
        }
        let anchor = saved.invitation()?.anchor;
        let local = saved.identity();
        let gate = self.gate.clone();
        let dialer = self.service_dialer();
        let budget = self.channel_budget.clone();
        let feed = NotificationRuntime::new(
            anchor.into(),
            miocube_types::NodeId::from_bytes(*local.as_bytes()),
            self.services.notification_counters.clone(),
            callback,
            move || {
                let saved = gate.service_snapshot().ok()?;
                let access = saved.service_access().ok()?;
                (saved.guest.is_none()
                    && saved.stage() == "Complete"
                    && saved.invitation().ok()?.anchor == anchor
                    && access.local == local
                    && access.member(local))
                .then_some(access)
            },
            move |subscription| dialer.start_notifications(subscription, budget.clone()),
        )?;
        if let Some(previous) = self
            .services
            .notifications
            .replace(Rc::downgrade(&feed))
            .upgrade()
        {
            previous.detach();
        }
        Ok(BrowserNotifications(feed))
    }

    pub async fn service_status(&self) -> Result<String, JsValue> {
        // A foreground read can beat a throttled background expiry timer.
        let saved = self.gate.read_membership()?.saved;
        let access = saved.service_access()?;
        let clipboard_guest = saved
            .guest
            .as_ref()
            .map(GuestInvitation::details)
            .transpose()
            .map_err(error)?
            .is_some_and(|scope| scope.service == Service::Clipboard);
        let terminal_guest = saved
            .guest
            .as_ref()
            .map(GuestInvitation::details)
            .transpose()
            .map_err(error)?
            .is_some_and(|scope| scope.service == Service::Terminal);
        let mut status = access
            .status(
                saved.guest.as_ref(),
                if terminal_guest {
                    false
                } else if clipboard_guest {
                    false
                } else {
                    files::capable()
                },
                if terminal_guest {
                    false
                } else if clipboard_guest {
                    false
                } else {
                    self.files.current().enabled()
                },
            )
            .map_err(error)?;
        if saved.guest.is_none() {
            status["services"]
                .as_array_mut()
                .ok_or_else(rejected)?
                .push(access.local_service_status(Service::Clipboard, false, false));
            for service in [
                Service::TcpForward,
                Service::UdpForward,
                Service::Web,
                Service::Terminal,
                Service::DesktopInput,
                Service::Notifications,
            ] {
                status["services"]
                    .as_array_mut()
                    .ok_or_else(rejected)?
                    .push(access.local_service_status(service, false, false));
            }
        }
        Ok(status.to_string())
    }
    pub fn guest_status(&self) -> Result<String, JsValue> {
        Ok(self
            .gate
            .read_membership()?
            .guest
            .map_or_else(|| "null".into(), |guest| guest.to_json().to_string()))
    }
    /// Edit one principal at the displayed revision; None for peer means guests.
    pub async fn edit_service_rule(
        &mut self,
        provider: String,
        service: String,
        expected_revision: Option<String>,
        peer: Option<String>,
        allowed: bool,
    ) -> Result<String, JsValue> {
        self.require_device_ready()?;
        let provider = provider.parse().map_err(error)?;
        let service = serde_json::from_value(serde_json::Value::String(service)).map_err(error)?;
        let observed = expected_revision
            .map(|id| id.parse())
            .transpose()
            .map_err(error)?;
        let target = match peer {
            Some(id) => RuleTarget::Peer(id.parse().map_err(error)?),
            None => RuleTarget::Guests,
        };
        self.commit_rule(move |saved| {
            saved
                .service_access()?
                .ledger
                .edit_rule(provider, service, observed, target, allowed)
                .map_err(error)
        })
        .await
    }

    pub async fn set_service_rule(
        &mut self,
        provider: String,
        service: String,
        previous: Option<String>,
        rule: String,
    ) -> Result<String, JsValue> {
        self.require_device_ready()?;
        let service: Service =
            serde_json::from_value(serde_json::Value::String(service)).map_err(error)?;
        let rule: ServiceRule = serde_json::from_str(&rule).map_err(error)?;
        if service == Service::Notifications && rule.guests {
            return Err(rejected());
        }
        let action = ServiceAction::SetRule {
            provider: provider.parse().map_err(error)?,
            service,
            previous: previous.map(|id| id.parse()).transpose().map_err(error)?,
            rule,
        };
        self.commit_rule(move |_| Ok(action)).await
    }
    pub async fn sync_services(&mut self, target: String) -> Result<String, JsValue> {
        self.require_device_ready()?;
        let deadline = n0_future::time::Instant::now() + self.caller_budget;
        let connection = self
            .connect_target_until(
                target.parse().map_err(error)?,
                crate::service_policy::POLICY_ALPN,
                deadline,
            )
            .await?;
        let _close = RequestConnection(Some(connection.clone()));
        self.services
            .sync_member(
                &connection,
                &self.gate,
                &self.files,
                MemberSyncMode::Full,
                deadline,
            )
            .await?;
        Ok("{\"saved_locally\":true}".into())
    }
    /// A path failure leaves the previously saved membership grant intact.
    pub async fn check_membership_removal(&mut self, target: String) -> Result<bool, JsValue> {
        self.require_device_ready()?;
        self.services
            .receive_removal_notice(
                &self.endpoint,
                self.target_address(target.parse().map_err(error)?)?,
                &self.gate,
                &self.files,
                n0_future::time::Instant::now() + self.caller_budget,
            )
            .await
    }
    pub async fn issue_guest(
        &mut self,
        provider_address: String,
        expires_unix_seconds: u64,
    ) -> Result<String, JsValue> {
        self.issue_service_guest(provider_address, "files".into(), expires_unix_seconds)
            .await
    }
    pub async fn issue_service_guest(
        &mut self,
        provider_address: String,
        service: String,
        expires_unix_seconds: u64,
    ) -> Result<String, JsValue> {
        self.require_device_ready()?;
        let service: Service =
            serde_json::from_value(serde_json::Value::String(service)).map_err(error)?;
        if !service.guest_supported() {
            return Err(error("service guest adapter unavailable"));
        }
        let created = crate::service_policy::now();
        if expires_unix_seconds <= created {
            return Err(error("guest deadline must be in the future"));
        }
        let provider: EndpointAddr = serde_json::from_str(&provider_address).map_err(error)?;
        let provider_id = VerifyingKey::from_bytes(provider.id.as_bytes()).map_err(error)?;
        let (issuer, mut bootstrap) = self.contact();
        bootstrap.sanitize_for_guest();
        let issuer = bootstrap.sanitize_endpoint_addr_for_guest(&issuer);
        let provider = bootstrap.sanitize_endpoint_addr_for_guest(&provider);
        self.gate
            .update_saved(|saved| {
                let access = saved.service_access()?;
                if !access.ledger.rule(provider_id, service).rule.guests {
                    return Err(rejected());
                }
                let token: [u8; 32] = rand::random();
                let (next, record) = saved.with_service_action(ServiceAction::InviteGuest {
                    provider: provider_id,
                    service,
                    token_hash: Hash::digest(token),
                    created,
                    expires: expires_unix_seconds,
                })?;
                let invitation = GuestInvitation {
                    anchor: saved.invitation()?.anchor,
                    issuer,
                    provider,
                    bootstrap,
                    record,
                    token,
                };
                let text = invitation.text().map_err(error)?;
                *saved = next;
                Ok(text)
            })
            .await
    }
    pub async fn redeem_guest(&mut self) -> Result<String, JsValue> {
        let saved = self.gate.installed().await?;
        let invitation = saved.guest.clone().ok_or_else(rejected)?;
        self.services
            .redeem_guest_invitation(
                &self.endpoint,
                &self.gate,
                &self.files,
                invitation,
                n0_future::time::Instant::now() + self.caller_budget,
            )
            .await?;
        self.refresh_service_snapshot().await?;
        self.guest_status()
    }
    pub async fn revoke_guest(&mut self, invitation: String) -> Result<String, JsValue> {
        let files = self.files.current();
        self.require_device_ready()?;
        let invitation = invitation.parse().map_err(error)?;
        let record = self
            .gate
            .update_saved_owned(move |saved| {
                if !saved
                    .service_access()?
                    .guest_inventory_at(crate::service_policy::now())
                    .any(|row| row.grant.invitation == invitation && row.can_revoke)
                {
                    return Err(rejected());
                }
                let (next, record) =
                    saved.with_service_action(ServiceAction::EndGuest { invitation })?;
                *saved = next;
                Ok(record)
            })
            .await?;
        files.enforce_access();
        Ok(Hash::digest(record).to_string())
    }
    pub fn guest_departure(&self) -> Result<String, JsValue> {
        let saved = self.gate.service_snapshot()?;
        let Some(exit) = saved.guest_exit()? else {
            return Ok("null".into());
        };
        let (_, _, receipt) = guest_confirmations(&saved, &exit)?;
        serde_json::to_string(&receipt).map_err(error)
    }

    /// Reuse only the verified local decision. A retry from the ended page
    /// cannot authorize a fresh decision for a different invitation.
    pub async fn end_guest(&mut self, expected_record: Option<String>) -> Result<String, JsValue> {
        let files = self.files.current();
        let mut exit = self
            .gate
            .update_saved_owned(move |saved| {
                let exit = match saved.guest_exit()? {
                    Some(exit) => {
                        if expected_record.is_some_and(|id| id != exit.receipt().record.to_string())
                        {
                            return Err(rejected());
                        }
                        exit
                    }
                    None => {
                        if expected_record.is_some()
                            || saved.guest_phase() != Some(GuestPhase::Active)
                        {
                            return Err(rejected());
                        }
                        let invitation = saved.guest.as_ref().ok_or_else(rejected)?.id();
                        let (next, _) =
                            saved.with_service_action(ServiceAction::EndGuest { invitation })?;
                        *saved = next;
                        saved.guest_exit()?.ok_or_else(rejected)?
                    }
                };
                Ok(exit)
            })
            .await?;
        files.enforce_access();
        let saved = self.gate.service_snapshot()?;
        // Presentation storage failure must not stop delivery to either peer.
        let cache = guest_confirmations(&saved, &exit);
        let mut receipt = match &cache {
            Ok((_, _, previous)) => previous.clone(),
            Err(_) => exit.receipt().clone(),
        };
        let mut persisted = Ok(());
        for row in receipt.delivery.clone() {
            if row.saved {
                continue;
            }
            let target = iroh_base::EndpointId::from_bytes(row.node.as_bytes()).map_err(error)?;
            let deliver = async {
                let connection = connect_guest(
                    &self.endpoint,
                    &self.gate,
                    target,
                    n0_future::time::Instant::now() + self.caller_budget,
                )
                .await?;
                let _close = RequestConnection(Some(connection.clone()));
                let exchange = connection.open_control_exchange().await.map_err(error)?;
                write_guest(
                    &exchange,
                    &GuestRequest::End {
                        record: exit.record().to_vec(),
                    },
                )
                .await
                .map_err(error)?;
                exchange.finish_send().await.map_err(error)?;
                let reply: serde_json::Value = read_guest(&exchange).await.map_err(error)?;
                if reply["saved_locally"] != true {
                    return Err(error("guest exit was not acknowledged as saved"));
                }
                Ok::<_, JsValue>(())
            };
            if matches!(
                n0_future::time::timeout(self.caller_budget, deliver).await,
                Ok(Ok(()))
            ) {
                exit.acknowledge(row.node).map_err(error)?;
                receipt = saved
                    .membership_stage(saved.guest_phase())
                    .guest_departure(Some(&exit), Some(&receipt), [row.node])
                    .ok_or_else(rejected)?;
                if let Ok((store, key, _)) = &cache {
                    persisted =
                        store.set_item(key, &serde_json::to_string(&receipt).map_err(error)?);
                }
            }
        }
        cache?;
        persisted?;
        serde_json::to_string(&receipt).map_err(error)
    }
    pub async fn refresh_service_state(&mut self) -> Result<(), JsValue> {
        self.refresh_service_snapshot().await
    }
}
// This presentation cache never supplies a decision, target or credential.
// Reconstruct those from the leased ledger even if the cache is missing.
fn guest_confirmations(
    saved: &SavedNode,
    exit: &GuestExit,
) -> Result<(web_sys::Storage, String, GuestDepartureReceipt), JsValue> {
    let store = web_sys::window()
        .ok_or_else(|| error("missing browser window"))?
        .local_storage()?
        .ok_or_else(|| error("guest receipt storage unavailable"))?;
    let key = format!("miocube-guest-departure:{}", saved.identity());
    let previous = store
        .get_item(&key)?
        .and_then(|raw| serde_json::from_str::<GuestDepartureReceipt>(&raw).ok());
    let receipt = saved
        .membership_stage(saved.guest_phase())
        .guest_departure(Some(exit), previous.as_ref(), [])
        .ok_or_else(rejected)?;
    Ok((store, key, receipt))
}

impl BrowserNetwork {
    async fn commit_rule(
        &self,
        edit: impl FnOnce(&SavedNode) -> Result<ServiceAction, JsValue> + 'static,
    ) -> Result<String, JsValue> {
        let files = self.files.current();
        let record = self
            .gate
            .update_saved_owned(move |saved| {
                let (next, record) = saved.with_service_action(edit(saved)?)?;
                *saved = next;
                Ok(record)
            })
            .await?;
        files.enforce_access();
        Ok(Hash::digest(record).to_string())
    }
}

async fn connect_guest(
    endpoint: &RestrictedEndpoint,
    gate: &BrowserGate,
    target: iroh_base::EndpointId,
    deadline: n0_future::time::Instant,
) -> Result<ControlOwner, JsValue> {
    gate.check_version().await?;
    let address = gate.service_snapshot()?.address_for(target)?;
    let connection = endpoint
        .connect_control_with_opts(
            address,
            crate::service_policy::GUEST_ALPN,
            iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline),
        )
        .await
        .map_err(error)?
        .await
        .map_err(error)?;
    Ok(Arc::new(connection).retain_control())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_transfer::{FileError, FileState, FileTaskStatus, FileTasks};
    use crate::management_action::ManagementAction;
    use futures_util::FutureExt;

    #[test]
    fn guest_stage_uses_the_signed_deadline_before_the_first_tick() {
        let mut issuer = SavedNode::fresh(*SigningKey::generate().as_bytes());
        issuer.create().unwrap();
        let token = [7u8; 32];
        let (_, record) = issuer
            .with_service_action(ServiceAction::InviteGuest {
                provider: issuer.identity(),
                service: Service::Files,
                token_hash: Hash::digest(token),
                created: 1,
                expires: 2,
            })
            .unwrap();
        let address = EndpointAddr::new(SecretKey::from_bytes(&issuer.key).public());
        let invitation = GuestInvitation {
            anchor: issuer.invitation().unwrap().anchor,
            issuer: address.clone(),
            provider: address,
            bootstrap: Default::default(),
            record,
            token,
        };
        let mut guest = SavedNode::fresh(*SigningKey::generate().as_bytes());
        guest
            .select_invitation(invitation.ordinary_contact().unwrap())
            .unwrap();
        guest.guest = Some(invitation);
        assert_eq!(guest.guest_phase(), Some(GuestPhase::Expired));
        assert_eq!(guest.stage(), "GuestExpired");
    }

    #[test]
    fn mixed_history_revokes_running_file_access_before_reporting_policy_error() {
        let local = SigningKey::generate();
        let peer_key = SigningKey::generate();
        let peer = peer_key.verifying_key();
        let mut saved = SavedNode::fresh(*local.as_bytes());
        saved.create().unwrap();
        let grant = saved
            .author_action(
                &saved.service_access().unwrap().auth,
                &local,
                ManagementAction::AddMember(peer),
            )
            .unwrap();
        let saved = saved.merge_records(vec![(grant, None)]).unwrap();
        let (saved, _) = saved
            .with_service_action(ServiceAction::SetRule {
                provider: saved.identity(),
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    allowed: [peer].into(),
                    ..Default::default()
                },
            })
            .unwrap();
        let access = saved.service_access().unwrap();
        assert!(access.can_receive(peer));

        // The peer signed a declaration while still a member. Its signature
        // remains valid, but the removal in this exchange ends its authority.
        let anchor = saved.invitation().unwrap().anchor;
        let declaration = access
            .ledger
            .author(
                anchor,
                &access.auth,
                &peer_key,
                ServiceAction::Declare {
                    provider: peer,
                    service: Service::Files,
                    previous: None,
                    capable: true,
                    enabled: true,
                },
            )
            .unwrap();
        let removal = saved
            .author_action(&access.auth, &local, ManagementAction::RemoveMember(peer))
            .unwrap();
        let removal_id = Hash::digest(&removal);
        let mut incoming = saved.service_bundle();
        incoming.management.push((removal, None));
        incoming.services.push(declaration);
        incoming.verify(anchor).unwrap();

        let tasks = FileTasks::default();
        let id = "ab".repeat(16);
        let mut task =
            FileTaskStatus::new(id.clone(), "receive", peer.to_string(), "a.txt".into(), 1);
        task.state = FileState::Transferring;
        let transfer = tasks.begin(task).unwrap();
        let mut disk = serde_json::to_string(&saved).unwrap();
        let installed = RefCell::new(saved.clone());
        let result = apply_exchange_history(
            &incoming,
            async |history| {
                let next = history.merge(&saved)?;
                disk = serde_json::to_string(&next).unwrap();
                installed.replace(next);
                Ok(())
            },
            || {
                let access = installed.borrow().service_access().unwrap();
                if !access.can_receive(peer) {
                    tasks.stop(&id, FileError::AccessRevoked).unwrap();
                }
            },
        )
        .now_or_never()
        .unwrap();

        assert_eq!(
            result.unwrap_err().as_string().as_deref(),
            Some("invalid service history")
        );
        assert!(transfer.is_cancelled());
        assert_eq!(tasks.stop_reason(&id), FileError::AccessRevoked);
        let reopened: SavedNode = serde_json::from_str(&disk).unwrap();
        let access = reopened.service_access().unwrap();
        assert!(access.auth.contains_operation(removal_id));
        assert!(!access.member(peer));
        assert_eq!(reopened.services.to_vec(), saved.services.to_vec());
    }
}

//! Durable Native adapter for the shared service ledger and public operations.
mod policy_commit;

pub use policy_commit::ApplyPending;
pub(crate) use policy_commit::LocalPolicyEdit;
use policy_commit::{FileDeclaration, PolicyCommit, PolicyImage, PolicyWrite};

use crate::virtual_network::NativeVirtualNetwork;
use crate::{
    control_protocol::AuthenticatedControl,
    forwarding::Protocol,
    native_client::ClientError,
    native_file_transfer::NativeFiles,
    native_forwarding::ServeConfig,
    native_network::NativeNetwork,
    native_notifications::NotificationRuntime,
    resources::ResourceEndpoint,
    service_policy::{
        GuestInvitation, GuestStatus, LocalGuestStatus, Service, ServiceAccess, ServiceAction,
        ServiceRule,
    },
    service_protocol::{
        MemberSync, MemberSyncMembership, MemberSyncMode, ServiceBundle, VerifiedMemberDelta,
    },
};
use miocube_types::host_ipc::{GuestDepartureReceipt, GuestPhase};
use p2panda_core::{Hash, VerifyingKey};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, Notify};

/// One writer per runtime. Reserve it before the node and service ledger;
/// readers and management-only revocations can run during staged file I/O.
pub(crate) struct PolicyCommits {
    writer: Arc<Mutex<()>>,
    receiver: std::sync::Mutex<ReceivePolicy>,
    node: Arc<Mutex<NativeNetwork>>,
    services: Arc<Mutex<NativeServices>>,
    files: Arc<NativeFiles>,
}

#[derive(Default)]
struct ReceivePolicy {
    // Disable drains without waiting for the writer. Fence its intent against
    // an enable that already finished NativeFiles' generation check.
    generation: u64,
    #[cfg(target_os = "linux")]
    preference: crate::native_files::FileReceiveFolder,
}

/// An admitted deny or management correction must survive rejection of
/// another record in the same batch. Report that error only after saving.
struct PreparedPolicy<T> {
    next: Option<ServiceAccess>,
    outcome: Result<T, ClientError>,
}

/// Directory setup succeeded, but authorization has not been published yet.
/// Cancellation must not leave a configured receiver for background sync to
/// advertise. Transfer the reservation with the drain so it cannot undo a
/// subsequent enable.
struct PendingReceiver<'a> {
    files: &'a Arc<NativeFiles>,
    writer: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for PendingReceiver<'_> {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            let files = self.files.clone();
            self.files.track_job(tokio::spawn(async move {
                if files.configured_enabled() {
                    files.disable().await;
                }
                drop(writer);
            }));
        }
    }
}

async fn verify_policy<T: Send + 'static>(
    verify: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, ClientError> {
    static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = WORKERS.acquire().await?;
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        verify()
    })
    .await??)
}

impl PolicyCommits {
    pub(crate) fn new(
        node: &Arc<Mutex<NativeNetwork>>,
        services: &Arc<Mutex<NativeServices>>,
        files: &Arc<NativeFiles>,
    ) -> Self {
        Self {
            writer: Arc::new(Mutex::new(())),
            receiver: Default::default(),
            node: node.clone(),
            services: services.clone(),
            files: files.clone(),
        }
    }

    pub(crate) async fn redeem_guest(
        &self,
        resources: &ResourceEndpoint,
    ) -> Result<Value, ClientError> {
        let invitation = self
            .services
            .lock()
            .await
            .guest
            .clone()
            .ok_or("not a guest invitation")?;
        let connection = resources
            .connect_control(invitation.issuer.clone(), crate::service_policy::GUEST_ALPN)
            .await?;
        let result = async {
            let exchange = connection.open_control_exchange().await?;
            crate::service_protocol::write_guest(
                &exchange,
                &crate::service_protocol::GuestRequest::Redeem {
                    invitation: invitation.id(),
                    token: invitation.token,
                },
            )
            .await?;
            let stage = self.node.lock().await.store.admission_history_stage();
            let bundle = ServiceBundle::read_guest_history(
                &exchange,
                &invitation,
                stage.checkpoint().await,
                |checkpoint| {
                    let stage = stage.clone();
                    async move { stage.save(&checkpoint).await.map_err(std::io::Error::other) }
                },
            )
            .await?;
            exchange.finish_send().await?;
            self.commit(async |tx| {
                let tx = tx.merge(bundle).await?;
                let access = tx.access()?;
                if !access.ledger.guest_access(
                    VerifyingKey::from_bytes(invitation.provider.id.as_bytes())?,
                    invitation.details()?.service,
                    access.local,
                    &access.auth,
                    crate::service_policy::now(),
                ) {
                    return Err("guest authorization incomplete".into());
                }
                Ok(())
            })
            .await?;
            stage
                .clear(Some((
                    crate::service_protocol::guest_history_binding(&invitation),
                    invitation.id(),
                )))
                .await?;
            Ok::<_, ClientError>(())
        }
        .await;
        connection.close(0u32.into(), b"guest redemption ended");
        result?;
        let node = self.node.lock().await;
        self.services
            .lock()
            .await
            .local_guest_status(&node)?
            .map(|guest| guest.to_json())
            .ok_or_else(|| "guest state missing".into())
    }

    async fn commit<T>(
        &self,
        edit: impl AsyncFnOnce(PolicyWrite<'_>) -> Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        let _writer = self.writer.lock().await;
        edit(PolicyWrite::lock(self).await).await
    }

    fn publish_access(
        services: &mut NativeServices,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        access: Arc<ServiceAccess>,
    ) {
        if let Some(notifications) = services
            .notifications
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            notifications.enforce_access(&access);
        }
        if let Some(vn) = services
            .virtual_network
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            vn.notify_shared_policy_changed(node, access.clone(), services.guest.is_some());
        }
        // Each service ledger write publishes here. Between writes only a new
        // committed management record or the wall clock can change access.
        let now = crate::service_policy::now();
        let next_expiry = access
            .ledger
            .next_guest_expiry(now)
            .into_iter()
            .chain(services.guest_expiry.filter(|expiry| *expiry > now))
            .min()
            .unwrap_or(u64::MAX);
        let published = PublishedAccess {
            revision: access.auth.revision(),
            valid_at: now..next_expiry,
        };
        if let Some(terminal) = services
            .terminal
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            terminal.enforce_shared_access(access.clone());
        }
        if let Some(web) = services.web.as_ref().and_then(std::sync::Weak::upgrade) {
            web.enforce_shared_access(access.clone());
        }
        if let Some(forwarding) = services
            .forwarding
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            forwarding.enforce_shared_access(access.clone());
        }
        if let Some(clipboard) = services
            .clipboard
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            clipboard.enforce_shared_access(access.clone());
        }
        if let Some(input) = services
            .desktop_input
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            input.enforce_shared_access(access.clone());
        }
        if let Some(stream) = services
            .desktop_stream
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            stream.enforce_shared_access(access.clone());
        }
        // A bad local invitation must not prevent enforcement of a committed deny.
        if let Err(error) = services.observe_guest(node, &access) {
            tracing::warn!(%error, "could not sample local guest status");
        }
        files.update_shared_access(access);
        if services
            .published_access
            .as_ref()
            .map(|old| old.valid_at.end)
            != Some(next_expiry)
        {
            services.expiry_changed.notify_one();
        }
        services.published_access = Some(published);
    }

    fn prepare_action(
        node: &NativeNetwork,
        access: &ServiceAccess,
        action: ServiceAction,
    ) -> Result<ServiceAccess, ClientError> {
        let record = access
            .ledger
            .author(node.anchor, &access.auth, &node.node_key, action)?;
        Ok(ServiceAccess {
            local: access.local,
            auth: access.auth.clone(),
            ledger: access.ledger.merge(node.anchor, &access.auth, &[record])?,
        })
    }

    // Membership is committed in the management store, not the service ledger.
    // Keep the node through publication but do not reserve the service writer
    // (a staged write reprojects against the current membership on return).
    pub(crate) async fn update_membership<T>(
        &self,
        edit: impl AsyncFnOnce(&mut NativeNetwork) -> Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        let mut node = self.node.lock().await;
        let result = edit(&mut node).await;
        let mut services = self.services.lock().await;
        if (result.is_ok() || services.access_refresh_due(&node))
            && let Err(error) = services.refresh_access(&node, &self.files).await
        {
            return Err(match result {
                Ok(_) => format!(
                    "membership update completed; applying local service access failed: {error}"
                ),
                Err(edit) => {
                    format!("{edit}; refreshing local service access also failed: {error}")
                }
            }
            .into());
        }
        result
    }

    pub(crate) async fn refresh_access(&self) -> Result<(), ClientError> {
        let node = self.node.lock().await;
        self.services
            .lock()
            .await
            .refresh_access(&node, &self.files)
            .await
    }

    pub(crate) async fn wait_for_expiry(&self) {
        let changed = self.services.lock().await.expiry_changed.clone();
        let Some(delay) = self.refresh_delay().await else {
            return changed.notified().await;
        };
        tokio::select! {
            _ = changed.notified() => {},
            _ = tokio::time::sleep(delay) => {},
        }
    }

    async fn refresh_delay(&self) -> Option<std::time::Duration> {
        let services = self.services.lock().await;
        let deadline = services.published_access.as_ref()?.valid_at.end;
        // Only nodes with guest state need a periodic wall-clock correction.
        if deadline == u64::MAX
            && services.guest.is_none()
            && !services
                .access_projection
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|p| p.access.ledger.next_guest_expiry(0).is_some())
        {
            return None;
        }
        let secs = deadline.saturating_sub(crate::service_policy::now()).min(1);
        Some(std::time::Duration::from_secs(secs))
    }

    pub(crate) async fn refresh_if_due(&self) -> Result<(), ClientError> {
        let node = self.node.lock().await;
        let mut services = self.services.lock().await;
        if services.access_refresh_due(&node) {
            services.refresh_access(&node, &self.files).await?;
        }
        Ok(())
    }

    pub(crate) async fn refresh_file_access(&self) -> Result<(), ClientError> {
        let node = self.node.lock().await;
        self.services
            .lock()
            .await
            .refresh_file_access(&node, &self.files)
            .await
    }

    async fn prepare_remote(
        services: &mut NativeServices,
        node: &mut NativeNetwork,
        files: &Arc<NativeFiles>,
        bundle: ServiceBundle,
    ) -> Result<PreparedPolicy<()>, ClientError> {
        // A rejected accompanying service head must never withhold a valid
        // management correction or the emergency revocations admitted with it.
        let current = services.snapshot(node).await?;
        let prefix = current.management.len();
        let anchor = node.anchor;
        let base = node.store.authorization_arc();
        let (management, auth, ledger, policy_error) =
            verify_policy(move || current.reconcile_verified(anchor, &bundle)).await?;
        if !Arc::ptr_eq(&base, &node.store.authorization_arc()) {
            return Err("management changed during reconciliation".into());
        }
        let additions = &management[prefix..];
        if !additions.is_empty() {
            if let Err(error) = node
                .store
                .apply_verified_history(&management, auth.clone())
                .await
            {
                services.refresh_access(node, files).await?;
                return Err(error.into());
            }
            // A previously retained dependent can now revoke access. Do not
            // install a ledger projected before that additional decision.
            services.refresh_access(node, files).await?;
            node.store.apply_ready().await?;
        }
        if node.store.authorization().revision() != auth.revision() {
            services.refresh_access(node, files).await?;
            return Err("authorization advanced during reconciliation".into());
        }
        let mut access = ServiceAccess {
            local: node.node_key.verifying_key(),
            auth,
            ledger,
        };
        let receipts = access.add_provider_receipts(&node.node_key);
        let next = if services.image.records != access.ledger.records() {
            Some(access)
        } else {
            Self::publish_access(services, node, files, Arc::new(access));
            None
        };
        let outcome = receipts
            .map_err(ClientError::from)
            .and_then(|_| policy_error.map_or(Ok(()), |error| Err(error.into())));
        Ok(PreparedPolicy { next, outcome })
    }

    fn prepare_record(
        node: &NativeNetwork,
        access: &ServiceAccess,
        bytes: Vec<u8>,
    ) -> Result<(ServiceAccess, Result<bool, ClientError>), ClientError> {
        let ledger = access.ledger.merge(node.anchor, &access.auth, &[bytes])?;
        let mut next = ServiceAccess {
            local: access.local,
            auth: access.auth.clone(),
            ledger,
        };
        let receipts = next
            .add_provider_receipts(&node.node_key)
            .map_err(ClientError::from);
        Ok((next, receipts))
    }

    fn prepare_apply(
        services: &NativeServices,
        node: &NativeNetwork,
        mut command: ServiceAction,
    ) -> Result<PreparedPolicy<Hash>, ClientError> {
        let access = services.access_shared(node)?;
        if let ServiceAction::Declare {
            provider,
            service,
            capable,
            enabled,
            ..
        } = &mut command
            && *provider == access.local
        {
            let protocol = match service {
                Service::TcpForward => Some(Protocol::Tcp),
                Service::UdpForward => Some(Protocol::Udp),
                _ => None,
            };
            let before = (*capable, *enabled);
            if let (Some(config), Some(protocol)) = (&services.initial_serve, protocol) {
                // Before attach_runtimes, NativeClient's startup declarations
                // use an off default. The loaded provider config owns that state.
                *enabled = config.provider_enabled(protocol);
            } else if *service == Service::Web && !*enabled {
                // Disabling Web currently discards its provider config.
                *capable = false;
            }
            if before != (*capable, *enabled)
                && let Some(previous) = access.ledger.declaration(*provider, *service)
                && (previous.capable, previous.enabled) == (*capable, *enabled)
                && access.declaration_is_current(&previous)
            {
                return Ok(PreparedPolicy {
                    next: None,
                    outcome: Ok(previous.revision),
                });
            }
        }
        let bytes = access
            .ledger
            .author(node.anchor, &access.auth, &node.node_key, command)?;
        let id = Hash::digest(&bytes);
        let (next, receipts) = Self::prepare_record(node, &access, bytes)?;
        Ok(PreparedPolicy {
            next: Some(next),
            outcome: receipts.map(|_| id),
        })
    }

    pub(crate) async fn apply(&self, action: ServiceAction) -> Result<Hash, ClientError> {
        self.commit(async |tx| Ok(tx.apply(action).await?.1)).await
    }

    fn prepare_declaration(
        services: &NativeServices,
        node: &NativeNetwork,
        service: Service,
        capable: bool,
        enabled: bool,
    ) -> Result<Option<ServiceAccess>, ClientError> {
        let access = services.access_shared(node)?;
        if services.guest.is_none()
            && let Some(action) = access.declaration_change(service, capable, enabled)
        {
            let mut next = Self::prepare_action(node, &access, action)?;
            next.add_provider_receipts(&node.node_key)?;
            Ok(Some(next))
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn commit_desktop_input(
        &self,
        input: &crate::native_desktop_input::NativeDesktopInput,
        enabled: Option<bool>,
    ) -> Result<(), ClientError> {
        self.commit(async |tx| {
            let access = tx.access()?;
            let (capable, active) = match enabled {
                Some(active) => {
                    if !access.member(access.local) {
                        return Err("desktop input requires membership".into());
                    }
                    (true, active)
                }
                None => {
                    let capability = input.capability();
                    if !capability.0
                        && access
                            .ledger
                            .declaration(access.local, Service::DesktopInput)
                            .is_none()
                    {
                        return Ok(());
                    }
                    capability
                }
            };
            let next = Self::prepare_declaration(
                &tx.services,
                &tx.node,
                Service::DesktopInput,
                capable,
                active,
            )?;
            let signed = next.is_some();
            let tx = tx
                .save_input(next, input, enabled, (capable, active))
                .await?;
            if signed {
                tx.services.notify_service_sync();
            }
            Ok(())
        })
        .await
    }

    /// Local routes and the TUN switch share the committed offer pins.
    pub(crate) async fn commit_virtual_network_settings<'a>(
        &self,
        prepare: impl FnOnce() -> Result<Option<LocalPolicyEdit<'a>>, ClientError>,
    ) -> Result<(), ClientError> {
        let _writer = self.writer.lock().await;
        let tx = PolicyWrite::lock(self).await;
        let local = prepare()?.map(LocalPolicyEdit::network).transpose()?;
        if let Some(local) = local {
            tx.save_network(None, local, |_| Ok(())).await?;
        }
        Ok(())
    }

    pub(crate) async fn commit_virtual_network<'a, T>(
        &self,
        vn: &Arc<NativeVirtualNetwork>,
        edit: impl FnOnce(
            &NativeNetwork,
            &ServiceAccess,
        ) -> Result<(Vec<ServiceAction>, T), ClientError>,
        prepare_local: impl FnOnce(&T, Option<Hash>) -> Result<Option<LocalPolicyEdit<'a>>, ClientError>,
    ) -> Result<(T, Option<Hash>), ClientError> {
        let (value, revision) = self
            .commit(async |mut tx| {
                let access = tx.access()?;
                vn.require_policy_editor(&tx.node, &access, tx.services.guest.is_some())?;
                let (actions, value) = edit(&tx.node, &access)?;
                let (next, revision) = Self::sign_virtual_network(&tx.node, &access, actions)?;
                let local = prepare_local(&value, revision)?
                    .map(LocalPolicyEdit::network)
                    .transpose()?;
                let check = |tx: &PolicyWrite<'_>| {
                    vn.require_policy_editor(&tx.node, &access, tx.services.guest.is_some())
                };
                if let Some(local) = local {
                    tx = tx.save_network(next, local, check).await?;
                } else if let Some(next) = next {
                    tx = tx.save_checked(next, check).await?;
                }
                if revision.is_some() {
                    tx.services.notify_service_sync();
                    vn.notify_signed_edit();
                }
                Ok((value, revision))
            })
            .await?;
        vn.finish_policy_edit(revision).await?;
        Ok((value, revision))
    }

    /// Sign a VN edit against the committed ledger, including any earlier
    /// selectors in the same edit. Publish once, after all actions validate.
    fn sign_virtual_network(
        node: &NativeNetwork,
        access: &ServiceAccess,
        actions: Vec<ServiceAction>,
    ) -> Result<(Option<ServiceAccess>, Option<Hash>), ClientError> {
        if actions.is_empty() {
            return Ok((None, None));
        }
        let mut access = access.clone();
        let key = &node.node_key;
        let mut last_action = None;
        for action in actions {
            use ServiceAction::*;
            let signed = match action {
                SetVirtualNetworkPool { ipv4, ipv6_ula } => {
                    let root = node.checked_genesis_key(node.saved_genesis_credential()?)?;
                    access.sign_virtual_network_pool(&root, ipv4, ipv6_ula)?
                }
                ClaimVirtualIpConflict { peer, salt } => {
                    access.sign_claim_virtual_ip_conflict(key, peer, salt)?
                }
                SetVirtualIpRule {
                    provider,
                    peer,
                    selector,
                    effect,
                } => access.sign_set_virtual_ip_rule(key, provider, peer, selector, effect)?,
                AdvertiseSubnetOffer {
                    provider,
                    prefix,
                    site_label,
                    backup_for_route_id,
                    priority,
                    label,
                } => access.sign_subnet_offer(
                    key,
                    provider,
                    prefix,
                    site_label,
                    backup_for_route_id,
                    priority,
                    label,
                )?,
                ApproveSubnetOffer {
                    offer_id,
                    route_id,
                    site_id,
                    priority,
                    backup_for_route_id,
                } => access.sign_subnet_approval(
                    key,
                    offer_id,
                    route_id,
                    site_id,
                    priority,
                    backup_for_route_id,
                )?,
                RevokeSubnetOffer { offer_id } => access.sign_revoke_subnet_offer(key, offer_id)?,
                WithdrawSubnetOffer { provider, offer_id } => {
                    access.sign_withdraw_subnet_offer(key, provider, offer_id)?
                }
                SetSubnetRule {
                    provider,
                    route_id,
                    site_id: Some(site_id),
                    approved_prefix: Some(approved_prefix),
                    peer,
                    sub_prefix,
                    selector,
                    effect,
                } => access.sign_bound_subnet_rule(
                    key,
                    provider,
                    route_id,
                    site_id,
                    approved_prefix,
                    peer,
                    sub_prefix,
                    selector,
                    effect,
                )?,
                _ => return Err("expected a signed virtual network action".into()),
            };
            last_action = Some(Hash::digest(&signed));
            access.ledger = access.ledger.merge(node.anchor, &access.auth, &[signed])?;
        }
        access.add_provider_receipts(&node.node_key)?;
        Ok((Some(access), last_action))
    }

    pub(crate) async fn edit_device_name(
        &self,
        edit: impl FnOnce(
            &mut crate::device_name::DeviceNaming,
            &p2panda_core::SigningKey,
        ) -> std::io::Result<()>,
    ) -> Result<(), ClientError> {
        let _writer = self.writer.lock().await;
        let tx = PolicyWrite::lock(self).await;
        let mut next = tx.node.device_naming.clone();
        edit(&mut next, &tx.node.node_key)?;
        tx.save_names(next, |_| Ok(())).await.map(drop)
    }

    pub(crate) async fn commit_forwarding(
        &self,
        forwarding: &crate::native_forwarding::NativeForwarding,
        edit: impl FnOnce(&mut ServeConfig) -> Result<(), ClientError>,
    ) -> Result<(), ClientError> {
        let (changed, directory_sync, declaration) = self
            .commit(async |mut tx| {
                let access = tx.access()?;
                if !access.member(access.local) {
                    return Err("forward provider requires membership".into());
                }
                // Snapshot under the host fence, but do not change admission
                // until both the host config and policy have been rechecked.
                let mut candidate = None;
                forwarding.apply_serve_config(|current| {
                    let mut next = current.clone();
                    edit(&mut next)?;
                    if &next != current {
                        candidate = Some((current.clone(), next));
                    }
                    Ok(None)
                })?;
                let changed = candidate.is_some();
                let directory_sync = if let Some((before, next)) = candidate {
                    let policy = tx.policy;
                    let directory = tx.node.directory.clone();
                    let storage = tx.services.storage.clone();
                    let path = directory.join(ServeConfig::FILE);
                    drop(tx);
                    let (file, next) = storage
                        .run(move || {
                            let file = crate::native_files::PrivateReplacement::stage(
                                &path,
                                &serde_json::to_vec(&next)?,
                            )?;
                            Ok::<_, ClientError>((file, next))
                        })
                        .await??;
                    tx = PolicyWrite::lock(policy).await;
                    tx.require_current(&access)?;
                    forwarding.apply_serve_config(|current| {
                        if current != &before {
                            return Err(
                                "forwarding configuration changed during preparation".into()
                            );
                        }
                        file.replace()?;
                        Ok(Some(next))
                    })?;
                    // serve.json is authoritative at rename. Keep revocations
                    // in force even if syncing or signing the projection fails.
                    drop(tx);
                    let synced = storage
                        .run(move || crate::native_files::sync_directory(&directory))
                        .await?;
                    tx = PolicyWrite::lock(policy).await;
                    synced
                } else {
                    Ok(())
                };
                let declaration = tx.declare_forwarding().await.map(drop);
                Ok((changed, directory_sync, declaration))
            })
            .await?;
        let result = async {
            for protocol in [Protocol::Tcp, Protocol::Udp] {
                forwarding.join_retired(protocol).await?;
            }
            directory_sync?;
            declaration
        }
        .await;
        match result {
            Err(source) if changed => Err(ApplyPending {
                context: "forwarding rules saved; applying the change failed",
                source,
            }
            .into()),
            result => result,
        }
    }

    pub(crate) async fn commit_clipboard(
        &self,
        capable: bool,
        enabled: bool,
        apply: impl FnOnce(),
    ) -> Result<(), ClientError> {
        self.commit(async |mut tx| {
            if let Some(next) = Self::prepare_declaration(
                &tx.services,
                &tx.node,
                Service::Clipboard,
                capable,
                enabled,
            )? {
                tx = tx.save(next).await?;
            }
            apply();
            // The host can change even if the signed declaration did not.
            tx.services.notify_service_sync();
            Ok(())
        })
        .await
    }

    pub(crate) async fn refresh_external_file_receiver(&self) -> Result<(), ClientError> {
        self.commit(async |tx| tx.declare_files(FileDeclaration::External).await.map(drop))
            .await
    }

    pub(crate) async fn enable_file_receiver(
        &self,
        directory: crate::native_file_transfer::ReceiveDirectory,
    ) -> Result<(), ClientError> {
        let writer = self.writer.clone().lock_owned().await;
        let generation = self.receiver.lock().unwrap().generation;
        let base = {
            let mut tx = PolicyWrite::lock(self).await;
            tx.services.require_verified_policy()?;
            tx.services
                .refresh_file_access(&tx.node, &self.files)
                .await?;
            tx.access()?
        };

        // Exactly one directory operation. NativeFiles checks its generation
        // across the RPC; a later disable must also win during policy staging.
        if self.receiver.lock().unwrap().generation != generation {
            return Err("file receiver superseded during preparation".into());
        }
        self.files.enable(directory).await?;
        let mut pending = PendingReceiver {
            files: &self.files,
            writer: Some(writer),
        };
        let result = async {
            let tx = PolicyWrite::lock(self).await;
            tx.require_current(&base)?;
            tx.declare_files(FileDeclaration::Enable(generation))
                .await?;
            Ok(())
        }
        .await;
        if result.is_err() && self.files.configured_enabled() {
            self.files.disable().await;
        }
        drop(pending.writer.take());
        result
    }

    pub(crate) fn invalidate_file_receiver(&self) {
        self.receiver.lock().unwrap().generation += 1;
    }

    pub(crate) async fn disable_file_receiver(&self) -> Result<(), ClientError> {
        self.invalidate_file_receiver();
        self.files.disable().await;
        self.commit(async |tx| tx.declare_files(FileDeclaration::Disable).await.map(drop))
            .await
    }

    pub(crate) async fn file_receiver_closed(&self) -> Result<(), ClientError> {
        self.invalidate_file_receiver();
        self.commit(async |tx| tx.declare_files(FileDeclaration::Closed).await.map(drop))
            .await
    }
}

pub(crate) struct NativeServices {
    path: PathBuf,
    image: Arc<PolicyImage>,
    storage: Arc<crate::native_files::PrivateFileOwner>,
    policy_unverified: bool,
    #[cfg(feature = "miocube-test-hooks")]
    fail_next_local_replace: bool,
    #[cfg(test)]
    fault: policy_commit::CommitFault,
    service_sync_notify: Option<Arc<Notify>>,
    access_projection: std::sync::Mutex<Option<AccessProjection>>,
    published_access: Option<PublishedAccess>,
    expiry_changed: Arc<Notify>,
    management_sync: Option<(Arc<crate::management_auth::ManagementAuth>, Arc<MemberSync>)>,
    receipts_checked: std::sync::Weak<ServiceAccess>,
    guest_expiry: Option<u64>,
    pub guest: Option<GuestInvitation>,
    // Scope validated at load, for the live activity inventory (no ACL read).
    guest_service: Option<Service>,
    clipboard: Option<std::sync::Weak<crate::native_clipboard::NativeClipboard>>,
    notifications: Option<std::sync::Weak<NotificationRuntime>>,
    initial_serve: Option<ServeConfig>,
    forwarding: Option<std::sync::Weak<crate::native_forwarding::NativeForwarding>>,
    web: Option<std::sync::Weak<crate::native_web::NativeWeb>>,
    terminal: Option<std::sync::Weak<crate::native_terminal::NativeTerminal>>,
    desktop_input: Option<std::sync::Weak<crate::native_desktop_input::NativeDesktopInput>>,
    desktop_stream: Option<std::sync::Weak<crate::desktop_stream::Provider>>,
    virtual_network: Option<std::sync::Weak<NativeVirtualNetwork>>,
}

struct PublishedAccess {
    revision: Hash,
    valid_at: std::ops::Range<u64>,
}

struct AccessProjection {
    anchor: crate::management_auth::NetworkAnchor,
    local: VerifyingKey,
    access: Arc<ServiceAccess>,
}

pub(crate) const GUEST_INVITATION_SEAL_PURPOSE: &str = "services.guest-invitation";

pub(crate) fn seal_guest_invitation_bytes(
    node_key: &[u8; 32],
    plaintext: &[u8],
) -> std::io::Result<Vec<u8>> {
    miocube_core::network_policy::seal_local_blob(
        node_key,
        GUEST_INVITATION_SEAL_PURPOSE,
        plaintext,
    )
}

pub(crate) fn open_guest_invitation_bytes(
    node_key: &[u8; 32],
    stored: &[u8],
) -> std::io::Result<zeroize::Zeroizing<Vec<u8>>> {
    miocube_core::network_policy::open_local_blob(
        node_key,
        GUEST_INVITATION_SEAL_PURPOSE,
        stored,
    )
}

impl NativeServices {
    pub(crate) fn set_service_sync_notify(&mut self, notify: Arc<Notify>) {
        self.service_sync_notify = Some(notify);
    }

    fn notify_service_sync(&self) {
        if let Some(notify) = &self.service_sync_notify {
            notify.notify_one();
        }
    }

    pub(crate) fn attach_virtual_network(&mut self, vn: std::sync::Weak<NativeVirtualNetwork>) {
        self.virtual_network = Some(vn);
    }

    pub(crate) fn attach_runtimes(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        clipboard: &Arc<crate::native_clipboard::NativeClipboard>,
        notifications: &Arc<NotificationRuntime>,
        forwarding: &Arc<crate::native_forwarding::NativeForwarding>,
        web: &Arc<crate::native_web::NativeWeb>,
        terminal: &Arc<crate::native_terminal::NativeTerminal>,
        desktop_input: &Arc<crate::native_desktop_input::NativeDesktopInput>,
        desktop_stream: &Arc<crate::desktop_stream::Provider>,
        access: impl Into<Arc<ServiceAccess>>,
    ) {
        // NativeClient attaches the runtimes before binding the endpoint.
        if let Some(config) = self.initial_serve.take() {
            forwarding.restore_serve_config(config);
        }
        self.clipboard = Some(Arc::downgrade(clipboard));
        self.notifications = Some(Arc::downgrade(notifications));
        self.forwarding = Some(Arc::downgrade(forwarding));
        self.web = Some(Arc::downgrade(web));
        self.terminal = Some(Arc::downgrade(terminal));
        self.desktop_input = Some(Arc::downgrade(desktop_input));
        self.desktop_stream = Some(Arc::downgrade(desktop_stream));
        PolicyCommits::publish_access(self, node, files, access.into());
    }

    pub(crate) async fn refresh_access(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
    ) -> Result<(), ClientError> {
        let access = self.access_shared(node)?;
        PolicyCommits::publish_access(self, node, files, access);
        Ok(())
    }

    fn access_refresh_due(&self, node: &NativeNetwork) -> bool {
        let now = crate::service_policy::now();
        self.published_access.as_ref().is_none_or(|published| {
            published.revision != node.store.authorization().revision()
                || !published.valid_at.contains(&now)
        })
    }

    fn require_file_access(&self, node: &NativeNetwork) -> Result<Arc<ServiceAccess>, ClientError> {
        let access = self.access_shared(node)?;
        if node.admission_stage() != crate::manual_admission::AdmissionStage::Complete
            && access.guest_pairs().is_empty()
        {
            return Err("membership required".into());
        }
        Ok(access)
    }

    async fn refresh_file_access(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
    ) -> Result<(), ClientError> {
        let access = self.require_file_access(node)?;
        PolicyCommits::publish_access(self, node, files, access);
        Ok(())
    }

    /// The runtime has exclusive access until the endpoint is bound.
    pub(crate) async fn declare_on_start(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        desktop_input: (bool, bool),
        clipboard_read: bool,
    ) -> Result<(), ClientError> {
        self.declare_desktop_input(node, files, desktop_input)
            .await?;
        self.declare_files(node, files, files.configured_enabled())
            .await?;
        self.declare_clipboard(node, files, clipboard_read, false)
            .await?;
        // The master switch alone is not consent to forward. An explicitly
        // enabled target is required, and the per-peer ACL still applies.
        let enabled = |protocol| {
            self.initial_serve
                .as_ref()
                .is_some_and(|serve| serve.provider_enabled(protocol))
        };
        for (service, capable, active) in [
            (Service::TcpForward, true, enabled(Protocol::Tcp)),
            (Service::UdpForward, true, enabled(Protocol::Udp)),
            (Service::Web, true, false),
            (Service::Terminal, false, false),
            (Service::Notifications, false, false),
        ] {
            if let Some(change) = self
                .access_shared(node)?
                .declaration_change(service, capable, active)
            {
                self.apply(node, files, change).await?;
            }
        }
        Ok(())
    }

    async fn declare_clipboard(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        capable: bool,
        enabled: bool,
    ) -> Result<(), ClientError> {
        let access = self.access_shared(node)?;
        if !access.member(access.local) || self.guest.is_some() {
            return Ok(());
        }
        if let Some(change) = access.declaration_change(Service::Clipboard, capable, enabled) {
            self.apply(node, files, change).await?;
        }
        Ok(())
    }
    async fn declare_files(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        enabled: bool,
    ) -> Result<(), ClientError> {
        let access = self.access_shared(node)?;
        if !access.member(access.local) || self.guest.is_some() {
            return Ok(());
        }
        if let Some(change) = access.declaration_change(Service::Files, true, enabled) {
            self.apply(node, files, change).await?;
        }
        Ok(())
    }

    async fn declare_desktop_input(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        (capable, enabled): (bool, bool),
    ) -> Result<(), ClientError> {
        let access = self.access_shared(node)?;
        if self.guest.is_none()
            && (capable
                || access
                    .ledger
                    .declaration(access.local, Service::DesktopInput)
                    .is_some())
            && let Some(change) = access.declaration_change(Service::DesktopInput, capable, enabled)
        {
            self.apply(node, files, change).await?;
        }
        Ok(())
    }
    pub(crate) fn saved_service_cutoff(
        node: &NativeNetwork,
    ) -> Result<crate::management_auth::ServiceFrontierCutoff, ClientError> {
        let image = PolicyImage::read(&node.directory.join("services.records"))?;
        let ledger = crate::service_policy::ServiceLedger::replay(
            node.anchor,
            &node.store.authorization(),
            &image.records,
        )?;
        Ok(ledger.service_frontier_cutoff()?)
    }

    pub async fn load(node: &NativeNetwork) -> Result<Self, ClientError> {
        let directory = node.directory.clone();
        let auth = node.store.authorization_arc();
        let local = node.node_key.verifying_key();
        let node_key_bytes = zeroize::Zeroizing::new(*node.node_key.as_bytes());
        let anchor = node.anchor;
        tokio::task::spawn_blocking(move || {
            let path = directory.join("services.records");
            let image = PolicyImage::read(&path)?;
            let guest = match std::fs::read(directory.join("services.guest-invitation")) {
                Ok(stored) => {
                    let bytes = open_guest_invitation_bytes(&node_key_bytes, &stored)?;
                    Some(GuestInvitation::decode(&bytes)?)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            if guest.as_ref().is_some_and(|g| g.anchor != anchor) {
                return Err("guest belongs to another network".into());
            }
            if image.records.len() > crate::service_policy::MAX_RECORDS {
                return Err(crate::service_policy::PolicyError::History.into());
            }
            let ledger =
                crate::service_policy::ServiceLedger::replay(anchor, &auth, &image.records)?;
            let projection = AccessProjection {
                local,
                anchor,
                access: Arc::new(ServiceAccess {
                    local,
                    auth: auth.as_ref().clone(),
                    ledger,
                }),
            };
            let guest_details = guest.as_ref().map(GuestInvitation::details).transpose()?;
            let state = Self {
                path,
                image: Arc::new(image),
                storage: Default::default(),
                policy_unverified: false,
                #[cfg(feature = "miocube-test-hooks")]
                fail_next_local_replace: false,
                #[cfg(test)]
                fault: Default::default(),
                service_sync_notify: None,
                access_projection: std::sync::Mutex::new(Some(projection)),
                published_access: None,
                expiry_changed: Default::default(),
                management_sync: None,
                receipts_checked: Default::default(),
                guest_expiry: guest_details.as_ref().map(|g| g.expires),
                guest_service: guest_details.map(|g| g.service),
                guest,
                clipboard: None,
                notifications: None,
                initial_serve: Some(ServeConfig::load(&directory)?),
                forwarding: None,
                web: None,
                terminal: None,
                desktop_input: None,
                desktop_stream: None,
                virtual_network: None,
            };
            Ok(state)
        })
        .await?
    }
    pub async fn snapshot(&self, node: &NativeNetwork) -> Result<ServiceBundle, ClientError> {
        self.sync_bundle(node, MemberSyncMode::Full).await
    }

    async fn sync_bundle(
        &self,
        node: &NativeNetwork,
        mode: MemberSyncMode,
    ) -> Result<ServiceBundle, ClientError> {
        self.require_verified_policy()?;
        let base = node.store.authorization_arc();
        let management = node
            .store
            .applied_records()
            .await?
            .into_iter()
            .map(|r| r.into_parts())
            .collect::<Vec<_>>();
        if management.len() != base.headers().len()
            || !Arc::ptr_eq(&base, &node.store.authorization_arc())
        {
            return Err("management publication in progress".into());
        }
        Ok(ServiceBundle {
            management,
            services: if mode == MemberSyncMode::Full {
                self.image.records.clone()
            } else {
                Vec::new()
            },
        })
    }

    async fn member_sync(
        &mut self,
        node: &NativeNetwork,
        mode: MemberSyncMode,
    ) -> Result<Arc<MemberSync>, ClientError> {
        self.require_verified_policy()?;
        if mode == MemberSyncMode::Management {
            let base = node.store.authorization_arc();
            if let Some((saved, sync)) = &self.management_sync
                && Arc::ptr_eq(saved, &base)
            {
                return Ok(sync.clone());
            }
            let bundle = self.sync_bundle(node, mode).await?;
            let sync = Arc::new(MemberSync::management(bundle.management));
            self.management_sync = Some((base, sync.clone()));
            return Ok(sync);
        }
        Ok(Arc::new(MemberSync::new(
            self.sync_bundle(node, mode).await?,
            node.device_naming.names.for_members(&node.store.nodes()),
            mode,
        )))
    }

    pub async fn access(&self, node: &NativeNetwork) -> Result<ServiceAccess, ClientError> {
        Ok(self.access_shared(node)?.as_ref().clone())
    }

    /// Read the committed authorization graph without loading or replaying its
    /// originals. Time-dependent guest checks still use the current clock.
    pub(crate) fn access_shared(
        &self,
        node: &NativeNetwork,
    ) -> Result<Arc<ServiceAccess>, ClientError> {
        let auth = node.store.authorization();
        let local = node.node_key.verifying_key();
        let mut projection = self.access_projection.lock().unwrap();
        if let Some(saved) = projection.as_ref()
            && saved.anchor == node.anchor
            && saved.local == local
            && saved.access.auth.revision() == auth.revision()
        {
            return Ok(saved.access.clone());
        }
        if self.image.records.len() > crate::service_policy::MAX_RECORDS {
            return Err(crate::service_policy::PolicyError::History.into());
        }
        let ledger =
            crate::service_policy::ServiceLedger::replay(node.anchor, &auth, &self.image.records)?;
        let access = Arc::new(ServiceAccess {
            local,
            auth: auth.clone(),
            ledger,
        });
        *projection = Some(AccessProjection {
            anchor: node.anchor,
            local,
            access: access.clone(),
        });
        Ok(access)
    }

    pub(crate) fn local_guest_status(
        &self,
        node: &NativeNetwork,
    ) -> Result<Option<LocalGuestStatus>, ClientError> {
        if self.guest.is_none() {
            return Ok(None);
        }
        let access = self.access_shared(node)?;
        self.observe_guest(node, &access)
    }

    fn observe_guest(
        &self,
        node: &NativeNetwork,
        access: &ServiceAccess,
    ) -> Result<Option<LocalGuestStatus>, ClientError> {
        let guest = self
            .guest
            .as_ref()
            .map(|invitation| access.local_guest_status(invitation))
            .transpose()?;
        node.store
            .changes
            .publish_membership(false, guest.as_ref().map(|status| status.phase));
        Ok(guest)
    }

    fn status_access(
        &self,
        node: &NativeNetwork,
    ) -> Result<(Arc<ServiceAccess>, Option<GuestStatus>), ClientError> {
        let scope = self
            .guest
            .as_ref()
            .map(GuestInvitation::details)
            .transpose()?;
        Ok((self.access_shared(node)?, scope))
    }

    // Startup and callers holding borrowed node/ledger references cannot
    // release their caller's guards. Use the same atomic replacement here.
    async fn commit_locked<T>(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        edit: PreparedPolicy<T>,
    ) -> Result<T, ClientError> {
        if let Some(next) = edit.next {
            PolicyCommit::save_locked(self, node, files, next).await?;
            self.notify_service_sync();
        }
        edit.outcome
    }

    pub(crate) async fn apply(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        action: ServiceAction,
    ) -> Result<Hash, ClientError> {
        let edit = PolicyCommits::prepare_apply(self, node, action)?;
        self.commit_locked(node, files, edit).await
    }

    pub(crate) async fn merge(
        &mut self,
        node: &mut NativeNetwork,
        files: &Arc<NativeFiles>,
        bundle: ServiceBundle,
    ) -> Result<(), ClientError> {
        let edit = PolicyCommits::prepare_remote(self, node, files, bundle).await?;
        self.commit_locked(node, files, edit).await
    }
}

impl PolicyWrite<'_> {
    async fn commit_prepared<T>(
        mut self,
        edit: PreparedPolicy<T>,
    ) -> Result<(Self, T), ClientError> {
        if let Some(next) = edit.next {
            self = self.save(next).await?;
            self.services.notify_service_sync();
        }
        Ok((self, edit.outcome?))
    }

    async fn apply(self, action: ServiceAction) -> Result<(Self, Hash), ClientError> {
        let edit = PolicyCommits::prepare_apply(&self.services, &self.node, action)?;
        self.commit_prepared(edit).await
    }

    async fn merge(mut self, bundle: ServiceBundle) -> Result<Self, ClientError> {
        let edit = PolicyCommits::prepare_remote(
            &mut self.services,
            &mut self.node,
            &self.policy.files,
            bundle,
        )
        .await?;
        let (tx, ()) = self.commit_prepared(edit).await?;
        Ok(tx)
    }

    async fn declare_forwarding(mut self) -> Result<Self, ClientError> {
        let forwarding = self
            .services
            .forwarding
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        let Some(forwarding) = forwarding else {
            return Ok(self);
        };
        let access = self.access()?;
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            let service = protocol.service();
            let enabled = forwarding.provider_enabled(protocol);
            if let Some(change) = access
                .declaration_change(service, true, enabled)
                .or_else(|| access.refresh_declaration(service, true, enabled))
            {
                self = self.apply(change).await?.0;
            }
        }
        Ok(self)
    }

    async fn refresh_local_declarations(mut self) -> Result<Self, ClientError> {
        use std::sync::Weak;

        // Also repairs the declaration if a shutdown interrupted publication
        // after the private configuration was committed.
        self = self.declare_forwarding().await?;
        if let Some(notifications) = self.services.notifications.as_ref().and_then(Weak::upgrade)
            && self.services.guest.is_none()
        {
            let (capable, enabled) = notifications.declaration();
            let access = self.access()?;
            let service = Service::Notifications;
            if let Some(change) = access
                .declaration_change(service, capable, enabled)
                .or_else(|| access.refresh_declaration(service, capable, enabled))
            {
                self = self.apply(change).await?.0;
            }
        }
        let clipboard = self.services.clipboard.as_ref().and_then(Weak::upgrade);
        let clipboard_enabled = clipboard
            .as_ref()
            .is_some_and(|clipboard| clipboard.status().enabled);
        let probed_read = clipboard
            .as_ref()
            .and_then(|clipboard| clipboard.probed_capability())
            .map(|capability| capability.read);
        if let Some(capable) = probed_read
            && self.services.guest.is_none()
            && let Some(change) = self.access()?.declaration_change(
                Service::Clipboard,
                capable,
                capable && clipboard_enabled,
            )
        {
            // A companion can come and go without changing membership or the
            // saved enable setting. Publish its live availability in full sync.
            self = self.apply(change).await?.0;
        }
        let access = self.access()?;
        if !access.has_stale_local_declarations() {
            return Ok(self);
        }
        let (clipboard_capable, clipboard_enabled) = match probed_read {
            Some(capable) => (capable, capable && clipboard_enabled),
            None if clipboard_enabled => (true, true),
            None => {
                let policy = self.policy;
                drop(self);
                let capability = crate::system_clipboard::current_capability().await;
                self = Self::lock(policy).await;
                self.require_current(&access)?;
                (capability.read, false)
            }
        };
        let web_enabled = self
            .services
            .web
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|web| web.provider_enabled());
        let (terminal_capable, terminal_enabled) = self
            .services
            .terminal
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or((false, false), |terminal| terminal.provider_capability());
        let (input_capable, input_enabled) = self
            .services
            .desktop_input
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or((false, false), |input| input.capability());
        self = self.declare_files(FileDeclaration::RefreshStale).await?;
        let declarations = [
            (Service::Clipboard, clipboard_capable, clipboard_enabled),
            (Service::Web, web_enabled, web_enabled),
            (Service::Terminal, terminal_capable, terminal_enabled),
            (Service::DesktopInput, input_capable, input_enabled),
        ];
        for (service, capable, enabled) in declarations {
            if let Some(change) = access.refresh_declaration(service, capable, enabled) {
                self = self.apply(change).await?.0;
            }
        }
        let enabled = self
            .services
            .desktop_stream
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|stream| stream.persisted_enabled());
        let capable = enabled || crate::desktop_stream::stream_capable(&access);
        if let Some(change) = access.refresh_declaration(Service::DesktopStream, capable, enabled) {
            self = self.apply(change).await?.0;
        }
        Ok(self)
    }

    async fn merge_member_sync(
        mut self,
        delta: VerifiedMemberDelta,
        admitted: &MemberSyncAdmission,
        mode: MemberSyncMode,
    ) -> Result<Self, ClientError> {
        require_current_member_sync_access(&self.node, admitted)?;
        self.services.require_verified_policy()?;
        let current = self.node.store.authorization_arc();
        if mode != delta.sync.mode() {
            return Err("unexpected member sync mode".into());
        }
        if !delta.matches_base(&current) {
            // A paged read advances the base itself, before each saved ACK.
            // SQLite can also settle a local successor between pages. Require
            // the exact publication and every verified addition, not identical
            // ordering between the wire projection and the settled history.
            if !Arc::ptr_eq(&current, &admitted.expected.lock().unwrap())
                || !delta
                    .sync
                    .bundle
                    .management
                    .iter()
                    .all(|(header, _)| current.contains_operation(Hash::digest(header)))
            {
                return Err("management changed during policy exchange".into());
            }
        } else if !delta.sync.bundle.management.is_empty() {
            self.node
                .store
                .apply_member_delta(&current, &delta.sync.bundle.management, delta.auth)
                .await?;
            // commit_view has already published the new authorization.
        }
        self.finish_member_sync(delta.sync, admitted).await
    }

    async fn finish_member_sync(
        mut self,
        sync: MemberSync,
        admitted: &MemberSyncAdmission,
    ) -> Result<Self, ClientError> {
        if self.services.access_refresh_due(&self.node) {
            self.services
                .refresh_access(&self.node, &self.policy.files)
                .await?;
        }
        require_current_member_sync_access(&self.node, admitted)?;
        let base = self.access()?;
        let mode = sync.mode();
        let incoming = sync.bundle.services;
        let changed = mode == MemberSyncMode::Full
            && !incoming.is_empty()
            && incoming != base.ledger.records();
        let checked = self
            .services
            .receipts_checked
            .upgrade()
            .is_some_and(|access| Arc::ptr_eq(&base, &access));
        if changed || !checked {
            let policy = self.policy;
            let key = self.node.node_key.clone();
            let anchor = self.node.anchor;
            let snapshot = base.clone();
            drop(self);
            let (next, receipts, rejected) = verify_policy(move || {
                let mut next = snapshot.as_ref().clone();
                let rejected = if changed {
                    let (ledger, error) =
                        snapshot.ledger.reconcile(anchor, &snapshot.auth, &incoming);
                    next.ledger = ledger;
                    error
                } else {
                    None
                };
                let receipts = next.add_provider_receipts(&key);
                Ok((next, receipts, rejected))
            })
            .await?;
            self = Self::lock(policy).await;
            self.require_current(&base)?;
            require_current_member_sync_access(&self.node, admitted)?;
            if next.ledger.records() != base.ledger.records() {
                self = self
                    .save_checked(next, |tx| {
                        require_current_member_sync_access(&tx.node, admitted)
                    })
                    .await?;
                self.services.notify_service_sync();
            }
            // A failed receipt must remain due, even after a partial commit.
            receipts?;
            self.services.receipts_checked = Arc::downgrade(&self.access()?);
            if let Some(error) = rejected {
                return Err(error.into());
            }
        }
        if !mode.carries_names() {
            return Ok(self);
        }
        let mut next = self.node.device_naming.clone();
        next.names
            .merge_members(&self.node.store.nodes(), sync.device_names);
        self.save_names(next, |node| {
            require_current_member_sync_access(node, admitted)
        })
        .await
    }

    async fn save_names(
        mut self,
        next: crate::device_name::DeviceNaming,
        check: impl Fn(&NativeNetwork) -> Result<(), ClientError>,
    ) -> Result<Self, ClientError> {
        if next != self.node.device_naming {
            let before = self.node.device_naming.clone();
            let policy = self.policy;
            let base = self.access()?;
            let local = base.local;
            let directory = self.node.directory.clone();
            let path = directory.join(crate::native_network::DEVICE_NAMES);
            let storage = self.services.storage.clone();
            drop(self);
            let (file, next) = storage
                .run(move || {
                    let file = crate::native_files::PrivateReplacement::stage(
                        &path,
                        &next.to_native_storage(local)?,
                    )?;
                    Ok::<_, ClientError>((file, next))
                })
                .await??;
            self = Self::lock(policy).await;
            self.require_current(&base)?;
            check(&self.node)?;
            if self.node.device_naming != before {
                return Err("device names changed during preparation".into());
            }
            file.replace()?;
            self.node.install_device_naming(next);
            drop(self);
            storage
                .run(move || crate::native_files::sync_directory(&directory))
                .await??;
            self = Self::lock(policy).await;
            check(&self.node)?;
        }
        Ok(self)
    }
}

pub(crate) async fn serve_policy(
    connection: iroh::endpoint::Connection,
    policy: Arc<PolicyCommits>,
    deadline: tokio::time::Instant,
    commits: tokio_util::task::TaskTracker,
) -> Result<(), ClientError> {
    let node = &policy.node;
    let result = async {
        let admitted = {
            let node = node.lock().await;
            member_sync_admission(&node, &connection)?
        };
        let known = admitted.expected.lock().unwrap().clone();
        let (mut stream, remote) = tokio::time::timeout_at(deadline, async {
            let mut stream = crate::data_stream::DataStream::accept(&connection).await?;
            let remote = MemberSync::read_delta(&mut stream, known, |page| {
                retain_member_page(&policy, &admitted, &commits, page)
            })
            .await?;
            Ok::<_, std::io::Error>((stream, remote))
        })
        .await??;
        let mode = remote.sync.mode();
        let response = policy
            .commit(async |mut tx| {
                require_current_member_sync_access(&tx.node, &admitted)?;
                tx = tx.merge_member_sync(remote, &admitted, mode).await?;
                if mode == MemberSyncMode::Full {
                    tx = tx.refresh_local_declarations().await?;
                }
                tx.services.member_sync(&tx.node, mode).await
            })
            .await?;
        tokio::time::timeout_at(deadline, async {
            response.write_resuming(&mut stream).await?;
            stream.finish()
        })
        .await??;
        // FIN may still be queued behind other relay traffic. The requester
        // closes after saving the response; keep its original exchange budget.
        let _ = tokio::time::timeout_at(deadline, connection.closed()).await;
        Ok(())
    }
    .await;
    connection.close(0u32.into(), b"service policy exchange ended");
    result
}

#[derive(Clone)]
struct MemberSyncAdmission {
    proof: Arc<crate::admission_proof::BootstrapProof>,
    membership: MemberSyncMembership,
    expected: Arc<std::sync::Mutex<Arc<crate::management_auth::ManagementAuth>>>,
}

fn member_sync_admission(
    node: &NativeNetwork,
    connection: &iroh::endpoint::Connection,
) -> Result<MemberSyncAdmission, ClientError> {
    let proof = node
        .admission_gate()
        .proof_for(connection)
        .ok_or("member synchronization access revoked")?;
    let membership = MemberSyncMembership::capture(
        &node.store.authorization(),
        node.node_key.verifying_key(),
        connection.remote_id(),
    )
    .ok_or("member synchronization access revoked")?;
    Ok(MemberSyncAdmission {
        proof,
        membership,
        expected: Arc::new(std::sync::Mutex::new(node.store.authorization_arc())),
    })
}

fn require_current_member_sync_access(
    node: &NativeNetwork,
    admitted: &MemberSyncAdmission,
) -> Result<(), ClientError> {
    if node
        .admission_gate()
        .accepts_member_history(&admitted.proof)
        && admitted
            .membership
            .is_current(&node.store.authorization(), node.node_key.verifying_key())
    {
        Ok(())
    } else {
        Err("member synchronization access revoked".into())
    }
}

async fn retain_member_page(
    policy: &Arc<PolicyCommits>,
    admitted: &MemberSyncAdmission,
    commits: &tokio_util::task::TaskTracker,
    mut records: crate::service_protocol::ManagementRecords,
) -> std::io::Result<()> {
    let policy = policy.clone();
    let admitted = admitted.clone();
    // The core ACK callback owns the bytes but not the reader's temporary
    // projection. Recheck only this suffix off-worker, against the same Arc.
    let base = admitted.expected.lock().unwrap().clone();
    let snapshot = base.clone();
    let (records, verified) = verify_policy(move || {
        // read_delta already verified the full page. Its wire view cannot
        // know which pending local records a previous page made ready.
        records.retain(|(header, _)| !snapshot.contains_operation(Hash::digest(header)));
        let mut auth = snapshot.as_ref().clone();
        auth.replay_page(&records).map_err(std::io::Error::other)?;
        Ok((records, Arc::new(auth)))
    })
    .await
    .map_err(|error| std::io::Error::other(error.to_string()))?;
    commits
        .spawn(async move {
            policy
                .update_membership(async |node| {
                    require_current_member_sync_access(node, &admitted)?;
                    if records.is_empty() {
                        if !Arc::ptr_eq(&base, &node.store.authorization_arc()) {
                            return Err("management changed during policy exchange".into());
                        }
                    } else {
                        node.store
                            .apply_member_delta(&base, &records, verified)
                            .await?;
                    }
                    *admitted.expected.lock().unwrap() = node.store.authorization_arc();
                    require_current_member_sync_access(node, &admitted)?;
                    Ok(())
                })
                .await
        })
        .await
        .map_err(std::io::Error::other)?
        .map_err(|error| std::io::Error::other(error.to_string()))
}

/// Only for peers that explicitly negotiated management summaries. The
/// legacy policy stream still begins with a MemberSync, never a digest.
pub(crate) async fn sync_management_summary(
    connection: &iroh::endpoint::Connection,
    stream: &mut crate::data_stream::DataStream,
    policy: &Arc<PolicyCommits>,
    requester: bool,
    deadline: tokio::time::Instant,
    commits: &tokio_util::task::TaskTracker,
) -> Result<(), ClientError> {
    let (admitted, base) = {
        let node = policy.node.lock().await;
        let admitted = member_sync_admission(&node, connection)?;
        let base = admitted.expected.lock().unwrap().clone();
        (admitted, base)
    };
    let matched =
        tokio::time::timeout_at(deadline, MemberSync::management_matches(stream, &base)).await??;
    if matched {
        return policy
            .commit(async |tx| {
                tx.services.require_verified_policy()?;
                if !Arc::ptr_eq(&base, &tx.node.store.authorization_arc()) {
                    return Err("management changed during summary exchange".into());
                }
                tx.finish_member_sync(MemberSync::management(Vec::new()), &admitted)
                    .await
                    .map(drop)
            })
            .await;
    }

    // Freeze both directions before applying the other peer's suffix.
    let history = {
        let node = policy.node.lock().await;
        require_current_member_sync_access(&node, &admitted)?;
        let records = node.store.applied_records().await?;
        if !Arc::ptr_eq(&base, &node.store.authorization_arc())
            || records.len() != base.headers().len()
        {
            return Err("management changed during summary exchange".into());
        }
        miocube_core::applied_history::AppliedHistory::from(
            records
                .into_iter()
                .map(|record| record.into_parts())
                .collect::<Vec<_>>(),
        )
    };
    if requester {
        tokio::time::timeout_at(deadline, MemberSync::write_management(stream, &history)).await??;
    }
    let remote = tokio::time::timeout_at(
        deadline,
        MemberSync::read_delta(stream, base, |page| {
            retain_member_page(policy, &admitted, commits, page)
        }),
    )
    .await??;
    policy
        .commit(async |tx| {
            tx.merge_member_sync(remote, &admitted, MemberSyncMode::Management)
                .await
                .map(drop)
        })
        .await?;
    if !requester {
        {
            let node = policy.node.lock().await;
            require_current_member_sync_access(&node, &admitted)?;
        }
        tokio::time::timeout_at(deadline, MemberSync::write_management(stream, &history)).await??;
    }
    Ok(())
}

pub(crate) async fn sync_member(
    connection: &iroh::endpoint::Connection,
    policy: &Arc<PolicyCommits>,
    mode: MemberSyncMode,
    deadline: tokio::time::Instant,
    commits: &tokio_util::task::TaskTracker,
) -> Result<(), ClientError> {
    let (snapshot, admitted) = policy
        .commit(async |mut tx| {
            if mode == MemberSyncMode::Full {
                tx = tx.refresh_local_declarations().await?;
            }
            let admitted = member_sync_admission(&tx.node, connection)?;
            Ok((tx.services.member_sync(&tx.node, mode).await?, admitted))
        })
        .await?;
    let known = admitted.expected.lock().unwrap().clone();
    let remote = tokio::time::timeout_at(deadline, async {
        let mut stream = crate::data_stream::DataStream::open(connection).await?;
        snapshot.write_resuming(&mut stream).await?;
        MemberSync::read_delta(&mut stream, known, |page| {
            retain_member_page(policy, &admitted, commits, page)
        })
        .await
    })
    .await??;
    policy
        .commit(async |tx| {
            tx.merge_member_sync(remote, &admitted, mode)
                .await
                .map(drop)
        })
        .await
}

#[derive(serde::Serialize, serde::Deserialize)]
struct GuestSaveAck {
    saved_locally: bool,
}

pub(crate) async fn serve_guest(
    connection: crate::control_protocol::ControlOwner,
    policy: Arc<PolicyCommits>,
) -> Result<(), ClientError> {
    use crate::control_protocol::AuthenticatedControl;
    use crate::service_protocol::{GuestRequest, read_guest, write_guest};
    let result = async {
        let exchange = connection.accept_control_exchange().await?;
        let request: GuestRequest = read_guest(&exchange).await?;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        match request {
            GuestRequest::Redeem { invitation, token } => {
                let bundle = policy
                    .commit(async |mut tx| {
                        let access = tx.access()?;
                        let status = access
                            .ledger
                            .guests()
                            .into_iter()
                            .find(|g| g.invitation == invitation)
                            .ok_or("unknown guest invitation")?;
                        if status.issuer != access.local {
                            return Err("wrong guest redemption node".into());
                        }
                        if access.ledger.redeem(
                            invitation,
                            &token,
                            peer,
                            &access.auth,
                            crate::service_policy::now(),
                        )? {
                            tx = tx
                                .apply(ServiceAction::BindGuest {
                                    invitation,
                                    guest: peer,
                                })
                                .await?
                                .0;
                        }
                        tx.services.snapshot(&tx.node).await
                    })
                    .await?;
                bundle.send_guest_history(&exchange, invitation).await?;
            }
            GuestRequest::End { record } => {
                if !crate::service_policy::ServiceLedger::is_guest_end(&record, peer) {
                    return Err("invalid guest exit".into());
                }
                policy
                    .commit(async |tx| {
                        let access = tx.access()?;
                        let (next, receipts) =
                            PolicyCommits::prepare_record(&tx.node, &access, record)?;
                        let tx = tx.save(next).await?;
                        if receipts? {
                            tx.services.notify_service_sync();
                        }
                        Ok(())
                    })
                    .await?;
                write_guest(
                    &exchange,
                    &GuestSaveAck {
                        saved_locally: true,
                    },
                )
                .await?;
            }
        }
        exchange.finish_send().await?;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            connection.revocation_handle().closed(),
        )
        .await;
        Ok(())
    }
    .await;
    connection.close(0u32.into(), b"guest operation ended");
    result
}

/// Facts about the local provider. Activity means ready to serve, not that a
/// peer is connected. A master switch can stay on while a provider detaches.
#[derive(Clone, Copy, Default)]
pub(crate) struct LocalServiceState {
    pub supported: bool,
    pub configured: bool,
    pub active: bool,
}

/// Virtual networking has its own policy, outside the provider ACL.
pub(crate) enum ActiveLocalService {
    Provider(Service),
    VirtualNetwork,
}

pub(crate) struct LocalServiceSnapshot {
    pub access: Arc<ServiceAccess>,
    states: BTreeMap<Service, LocalServiceState>,
    guest: Option<GuestInvitation>,
    guest_service: Option<Service>,
}

impl LocalServiceSnapshot {
    pub(crate) fn state(&self, service: Service) -> Option<LocalServiceState> {
        self.states.get(&service).copied()
    }

    fn legacy_status(&self) -> Result<Value, ClientError> {
        let first = self.guest_service.unwrap_or(Service::Files);
        let state = self.states[&first];
        let mut status = self
            .access
            .status(self.guest.as_ref(), state.supported, state.active)?;
        if self.guest.is_none() {
            let rows = status["services"]
                .as_array_mut()
                .ok_or("invalid service status")?;
            for (&service, state) in &self.states {
                // Desktop streaming has its own legacy status endpoint.
                if matches!(service, Service::Files | Service::DesktopStream) {
                    continue;
                }
                // The legacy input row reports the master even when the desktop is locked.
                let enabled = if service == Service::DesktopInput {
                    state.supported && state.configured
                } else {
                    state.active
                };
                let mut row = self
                    .access
                    .local_service_status(service, state.supported, enabled);
                if matches!(
                    service,
                    Service::TcpForward | Service::UdpForward | Service::Notifications
                ) {
                    row["master_enabled"] = json!(state.configured);
                }
                rows.push(row);
            }
        }
        Ok(status)
    }
}

impl crate::native_client::NativeClientRuntime {
    async fn deliver_guest_end(
        &self,
        address: &iroh::EndpointAddr,
        request: &crate::service_protocol::GuestRequest,
    ) -> Result<bool, ClientError> {
        let connection = self
            .resources
            .connect_control(address.clone(), crate::service_policy::GUEST_ALPN)
            .await?;
        let result = async {
            let exchange = connection.open_control_exchange().await?;
            crate::service_protocol::write_guest(&exchange, request).await?;
            exchange.finish_send().await?;
            let reply: GuestSaveAck = crate::service_protocol::read_guest(&exchange).await?;
            Ok(reply.saved_locally)
        }
        .await;
        connection.close(0u32.into(), b"guest exit ended");
        result
    }

    async fn provider_states(
        &self,
        guest_service: Option<Service>,
        clipboard_attached: bool,
        stream_supported: bool,
        probe_capability: bool,
    ) -> BTreeMap<Service, LocalServiceState> {
        let clipboard = if !probe_capability && !self.clipboard.status().enabled {
            self.clipboard.status()
        } else {
            self.clipboard.status_with_capability().await
        };
        let (tcp_switch, tcp_active) = self.forwarding.provider_status(Protocol::Tcp);
        let (udp_switch, udp_active) = self.forwarding.provider_status(Protocol::Udp);
        let web = self.web.provider_enabled();
        let (terminal, terminal_on) = self.terminal.provider_capability();
        let notifications = self.notifications.status();
        let capture = notifications.capture
            == miocube_types::notifications::NotificationCapabilityState::Ready;
        let (input_supported, input_configured, input_active) =
            self.desktop_input.provider_status();
        let stream = self
            .desktop_stream
            .status(self.resources.member_path_classifier());
        [
            (
                Service::Files,
                true,
                self.files.configured_enabled(),
                self.files.enabled(),
            ),
            (
                Service::Clipboard,
                clipboard_attached && clipboard.capability.read && clipboard.capability.write,
                self.clipboard.status().enabled,
                clipboard_attached && clipboard.enabled,
            ),
            (Service::TcpForward, true, tcp_switch, tcp_active),
            (Service::UdpForward, true, udp_switch, udp_active),
            (Service::Web, web, web, web),
            (Service::Terminal, terminal, terminal_on, terminal_on),
            (
                Service::Notifications,
                capture,
                notifications.enabled,
                capture && notifications.enabled,
            ),
            (
                Service::DesktopInput,
                input_supported,
                input_configured,
                input_active,
            ),
            (
                Service::DesktopStream,
                stream_supported || stream.host_ready,
                stream.enabled,
                stream.host_ready && stream.enabled,
            ),
        ]
        .into_iter()
        .filter(|(service, ..)| guest_service.is_none_or(|scope| scope == *service))
        .map(|(service, supported, configured, active)| {
            (
                service,
                LocalServiceState {
                    supported,
                    configured,
                    active,
                },
            )
        })
        .collect()
    }
}

impl crate::native_client::NativeClient {
    pub fn notifications(&self) -> &Arc<crate::native_notifications::NativeNotifications> {
        &self.notifications
    }

    pub fn notification_status(&self) -> miocube_types::notifications::NotificationHostStatus {
        self.notifications.status()
    }

    pub async fn enable_notifications(&self) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        runtime
            .policy
            .commit_notifications(&runtime.notifications, true)
            .await?;
        self.ensure_members_default_allow(crate::service_policy::Service::Notifications)
            .await;
        Ok(())
    }

    pub async fn disable_notifications(&self) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime
            .policy
            .commit_notifications(&runtime.notifications, false)
            .await
    }

    /// Stop this host's runtime and release its store without changing saved
    /// service settings. The owning host must unpublish the client first and
    /// open a new client to resume the node. Even an error is a cleanup
    /// result after retirement, not permission to republish this runtime.
    pub async fn retire_runtime(&self) -> Result<(), ClientError> {
        crate::local_api::retire(self).await
    }

    pub async fn join_guest(
        path: impl AsRef<std::path::Path>,
        invitation: &GuestInvitation,
        bind: std::net::Ipv4Addr,
    ) -> Result<Self, ClientError> {
        Self::join_guest_with_resources(path, invitation, bind, Default::default()).await
    }
    pub async fn join_guest_with_resources(
        path: impl AsRef<std::path::Path>,
        invitation: &GuestInvitation,
        bind: std::net::Ipv4Addr,
        local: crate::resources::ResourceConfig,
    ) -> Result<Self, ClientError> {
        let ordinary = invitation.ordinary_contact()?;
        let config = crate::client_contact::import_contact(local, ordinary.bootstrap())?;
        let node = NativeNetwork::join(
            path,
            crate::manual_admission::ManualInvitation::decode(&ordinary.material_bytes()?)?,
        )
        .await?;
        node.save_resource_configuration(&config)?;
        let raw_guest = zeroize::Zeroizing::new(invitation.encode()?);
        let sealed_guest = seal_guest_invitation_bytes(node.node_key.as_bytes(), &raw_guest)?;
        crate::native_files::write_private(
            &node.directory.join("services.guest-invitation"),
            &sealed_guest,
        )?;
        Self::start(node, bind).await
    }

    pub async fn guest_status(&self) -> Result<Option<Value>, ClientError> {
        Ok(self
            .local_guest_status()
            .await?
            .map(|guest| guest.to_json()))
    }

    pub async fn local_guest_status(&self) -> Result<Option<LocalGuestStatus>, ClientError> {
        let client_runtime = self.runtime();
        let node = client_runtime.node.lock().await;
        let state = client_runtime.services.lock().await;
        state.local_guest_status(&node)
    }
    pub async fn issue_guest(
        &self,
        provider: iroh::EndpointAddr,
        expires: u64,
    ) -> Result<GuestInvitation, ClientError> {
        self.issue_service_guest(provider, Service::Files, expires)
            .await
    }
    pub async fn issue_service_guest(
        &self,
        provider: iroh::EndpointAddr,
        service: Service,
        expires: u64,
    ) -> Result<GuestInvitation, ClientError> {
        self.issue_service_guest_with_options(provider, service, expires, false)
            .await
    }
    pub async fn issue_service_guest_with_options(
        &self,
        provider: iroh::EndpointAddr,
        service: Service,
        expires: u64,
        allow_private_relay_tokens: bool,
    ) -> Result<GuestInvitation, ClientError> {
        let provider = crate::resources::bounded_contact_hint(
            provider,
            crate::client_invitation::MAX_CONTACT_ADDRESSES,
        );
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        if !service.guest_supported() {
            return Err("service guest adapter unavailable".into());
        }
        let created = crate::service_policy::now();
        if expires <= created {
            return Err("guest deadline must be in the future".into());
        }
        let token: [u8; 32] = rand::random();
        client_runtime
            .policy
            .commit(async |tx| {
                let access = tx.access()?;
                let provider_id = VerifyingKey::from_bytes(provider.id.as_bytes())?;
                if !access.ledger.rule(provider_id, service).rule.guests {
                    return Err("guest sharing disabled by effective rule".into());
                }
                let record = access.ledger.author(
                    tx.node.anchor,
                    &access.auth,
                    &tx.node.node_key,
                    ServiceAction::InviteGuest {
                        provider: provider_id,
                        service,
                        token_hash: Hash::digest(token),
                        created,
                        expires,
                    },
                )?;
                let (issuer, mut bootstrap) = client_runtime.resources.invitation_contact()?;
                bootstrap.sanitize_for_guest_with_option(allow_private_relay_tokens);
                let issuer = bootstrap.sanitize_endpoint_addr_for_guest(&issuer);
                let provider = bootstrap.sanitize_endpoint_addr_for_guest(&provider);
                let invitation = GuestInvitation {
                    anchor: tx.node.anchor,
                    issuer,
                    provider,
                    bootstrap,
                    record,
                    token,
                };
                let _link = zeroize::Zeroizing::new(invitation.text()?);
                let (next, receipts) =
                    PolicyCommits::prepare_record(&tx.node, &access, invitation.record.clone())?;
                receipts?;
                let tx = tx.save(next).await?;
                tx.services.notify_service_sync();
                Ok(invitation)
            })
            .await
    }
    pub async fn redeem_guest(&self) -> Result<Value, ClientError> {
        let runtime = self.runtime();
        runtime.policy.redeem_guest(&runtime.resources).await
    }

    /// Only the absence of a guest invitation permits a member departure.
    /// A failed local commit is an error; a missing peer acknowledgement is not.
    pub(crate) async fn end_guest_if_present(
        &self,
    ) -> Result<Option<GuestDepartureReceipt>, ClientError> {
        let client_runtime = self.runtime();
        let Some(invitation) = client_runtime.services.lock().await.guest.clone() else {
            return Ok(None);
        };
        let mut exit = client_runtime
            .policy
            .commit(async |tx| {
                let access = tx.access()?;
                if let Some(exit) = access.local_guest_exit(invitation.id()) {
                    return Ok(exit);
                }
                let guest = access.local_guest_status(&invitation)?;
                if guest.scope.guest != Some(access.local)
                    || matches!(guest.phase, GuestPhase::Ended | GuestPhase::Expired)
                {
                    return Err("no bound guest access or local exit to deliver".into());
                }
                let invitation = invitation.id();
                let (tx, _) = tx.apply(ServiceAction::EndGuest { invitation }).await?;
                tx.access()?
                    .local_guest_exit(invitation)
                    .ok_or_else(|| "guest exit record missing".into())
            })
            .await?;
        let request = crate::service_protocol::GuestRequest::End {
            record: exit.record().to_vec(),
        };
        for target in exit.receipt().delivery.clone() {
            let address = [&invitation.issuer, &invitation.provider]
                .into_iter()
                .find(|address| crate::protocol_types::node_id(address.id) == target.node)
                .ok_or("guest exit contact mismatch")?;
            if client_runtime
                .deliver_guest_end(address, &request)
                .await
                .unwrap_or(false)
            {
                exit.acknowledge(target.node)?;
            }
        }
        Ok(Some(exit.receipt().clone()))
    }

    pub(crate) async fn local_service_snapshot(
        &self,
        clipboard_attached: bool,
        stream_supported: bool,
    ) -> Result<LocalServiceSnapshot, ClientError> {
        let runtime = self.runtime();
        let (access, guest, guest_service) = {
            let node = runtime.node.lock().await;
            let services = runtime.services.lock().await;
            let (access, scope) = services.status_access(&node)?;
            (access, services.guest.clone(), scope.map(|g| g.service))
        };
        let stream_supported = stream_supported || crate::desktop_stream::stream_capable(&access);
        let states = runtime
            .provider_states(guest_service, clipboard_attached, stream_supported, true)
            .await;
        Ok(LocalServiceSnapshot {
            access,
            states,
            guest,
            guest_service,
        })
    }

    pub(crate) async fn active_local_services(&self) -> Vec<ActiveLocalService> {
        let runtime = self.runtime();
        let guest_service = runtime.services.lock().await.guest_service;
        let mut active: Vec<_> = runtime
            .provider_states(guest_service, true, false, false)
            .await
            .into_iter()
            .filter(|(_, state)| state.active)
            .map(|(service, _)| ActiveLocalService::Provider(service))
            .collect();
        if runtime.virtual_network.is_running() {
            active.push(ActiveLocalService::VirtualNetwork);
        }
        active
    }

    pub async fn service_status(&self) -> Result<Value, ClientError> {
        self.local_service_snapshot(true, false)
            .await?
            .legacy_status()
    }

    /// The signed provider rule as shown in the scoped service status.
    pub async fn service_rule_status(
        &self,
        service: Service,
    ) -> Result<crate::service_policy::RuleStatus, ClientError> {
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let services = runtime.services.lock().await;
        let (access, scope) = services.status_access(&node)?;
        let provider = match scope {
            Some(scope) if scope.service == service => scope.provider,
            Some(_) => return Err("service is outside the guest scope".into()),
            None => access.local,
        };
        Ok(access.ledger.rule(provider, service))
    }

    /// Edit one explicit exception on this provider against the committed revision.
    pub async fn set_local_service_peer_rule(
        &self,
        service: Service,
        peer: VerifyingKey,
        allowed: bool,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        runtime
            .policy
            .commit(async |tx| {
                if tx.services.guest.is_some() {
                    return Err("a guest cannot edit local service rules".into());
                }
                let access = tx.access()?;
                let current = access.ledger.rule(access.local, service);
                if matches!(service, Service::DesktopInput | Service::Notifications)
                    && !crate::native_desktop_input::member_pair(&access, peer)
                {
                    return Err("service permission requires a current member".into());
                }
                let edit = access.ledger.edit_rule(
                    access.local,
                    service,
                    current.revision,
                    crate::service_policy::RuleTarget::Peer(peer),
                    allowed,
                )?;
                tx.apply(edit).await?;
                Ok(())
            })
            .await
    }

    /// `previous` is the revision observed by the editor. Do not rebase a
    /// stale edit here: the host must reload after PolicyError::StaleRevision.
    pub async fn set_service_rule(
        &self,
        provider: VerifyingKey,
        service: Service,
        previous: Option<Hash>,
        rule: ServiceRule,
    ) -> Result<Hash, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        client_runtime
            .policy
            .apply(ServiceAction::SetRule {
                provider,
                service,
                previous,
                rule,
            })
            .await
    }
    pub async fn revoke_guest(&self, invitation: Hash) -> Result<Hash, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        client_runtime
            .policy
            .apply(ServiceAction::EndGuest { invitation })
            .await
    }
    pub async fn sync_services(&self, address: iroh::EndpointAddr) -> Result<Value, ClientError> {
        self.runtime()
            .sync_full_services(address, crate::resources::ContactClass::Foreground)
            .await?;
        Ok(json!({"saved_locally":true}))
    }
}

impl crate::native_client::NativeClientRuntime {
    pub(crate) async fn sync_full_services(
        &self,
        address: iroh::EndpointAddr,
        class: crate::resources::ContactClass,
    ) -> Result<(), ClientError> {
        self.require_ready()?;
        let deadline = self.resources.contact_deadline();
        let max_attempts = if class == crate::resources::ContactClass::Foreground {
            4
        } else {
            1
        };
        let mut attempt_idx = 0usize;
        loop {
            attempt_idx += 1;
            let (connection, attempt) = self
                .resources
                .connect_data_attempt(
                    address.clone(),
                    crate::service_policy::POLICY_ALPN,
                    class,
                    deadline,
                )
                .await?;
            let result = sync_member(
                &connection,
                &self.policy,
                MemberSyncMode::Full,
                deadline.into(),
                &self.removal_commits,
            )
            .await;
            connection.close(0u32.into(), b"service policy exchange ended");
            let retryable_race = attempt_idx < max_attempts
                && result.as_ref().err().is_some_and(|e| {
                    e.to_string()
                        .contains("management changed during policy exchange")
                });
            if retryable_race {
                attempt.succeeded();
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                continue;
            }
            match &result {
                Ok(()) => attempt.succeeded(),
                Err(error) => {
                    attempt.failed(error.to_string());
                }
            }
            return result;
        }
    }
}

#[cfg(test)]
mod projection_tests {
    use super::policy_commit::CommitFault;
    use super::*;
    use crate::{
        desktop_input::{Input, Point, Rect},
        management_auth::ManagementExtension,
        native_desktop_input::{DesktopHost, FocusStop, HeldInput, NativeDesktopInput},
    };
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Header, SigningKey};
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn file_policy_publishes_only_after_save_and_uses_the_staged_writer() {
        let directory = tempfile::tempdir().unwrap();
        let peer = SigningKey::generate().verifying_key();
        let (policy, _) = stream_policy(directory.path(), &[peer]).await;
        let services = &policy.services;
        let files = &policy.files;
        policy
            .enable_file_receiver(crate::native_file_transfer::ReceiveDirectory::Fixed(
                directory.path().join("inbox"),
            ))
            .await
            .unwrap();
        assert!(files.enabled());

        let path = {
            let mut services = services.lock().await;
            std::mem::replace(&mut services.path, directory.path().join("absent/records"))
        };
        let before = PolicyImage::read(&path).unwrap().records;
        let error = policy.file_receiver_closed().await.unwrap_err();
        assert!(error.is::<std::io::Error>());
        assert_eq!(PolicyImage::read(&path).unwrap().records, before);
        assert_eq!(services.lock().await.image.records, before);
        assert!(
            files.enabled(),
            "a failed ledger save must not publish the declaration"
        );

        services.lock().await.path = path.clone();
        let staged = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        services.lock().await.fault = CommitFault::Staged(staged.clone(), resume.clone());
        let revoke = async {
            staged.notified().await;
            assert!(files.enabled(), "staging must not publish the declaration");
            read_and_revoke(&policy, peer).await;
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(policy.file_receiver_closed(), revoke)
        })
        .await
        .expect("policy staging blocked revocation");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed during preparation")
        );
        assert_eq!(PolicyImage::read(&path).unwrap().records, before);
        assert!(files.enabled());

        policy.file_receiver_closed().await.unwrap();
        assert_eq!(
            PolicyImage::read(&path).unwrap().records.len(),
            before.len() + 1
        );
        assert!(files.configured_enabled());
        assert!(
            !files.enabled(),
            "the live receiver already sees the saved declaration"
        );
        files.close().await;
        Arc::into_inner(policy.node)
            .unwrap()
            .into_inner()
            .close()
            .await;
    }

    async fn read_and_revoke(policy: &PolicyCommits, peer: VerifyingKey) {
        assert!(policy.writer.try_lock().is_err(), "lost writer reservation");
        {
            let node = policy.node.try_lock().expect("preparation pinned the node");
            let services = policy
                .services
                .try_lock()
                .expect("preparation pinned the ledger");
            let (access, _) = services.status_access(&node).unwrap();
            assert!(access.member(peer));
        }
        policy
            .update_membership(async |node| {
                member_record(node, peer, true).await;
                Ok(())
            })
            .await
            .unwrap();
        let node = policy.node.lock().await;
        assert!(
            !policy
                .services
                .lock()
                .await
                .access_shared(&node)
                .unwrap()
                .member(peer)
        );
    }

    #[tokio::test]
    async fn ordinary_policy_staging_does_not_pin_a_grant_over_member_removal() {
        let dir = tempfile::tempdir().unwrap();
        let peer = SigningKey::generate().verifying_key();
        let (policy, _) = stream_policy(dir.path(), &[peer]).await;
        let staged = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let grant = {
            let node = policy.node.lock().await;
            let mut services = policy.services.lock().await;
            services.fault = CommitFault::Staged(staged.clone(), resume.clone());
            let access = services.access_shared(&node).unwrap();
            let mut rule = ServiceRule::default();
            rule.set_peer_allowed(peer, true);
            ServiceAction::SetRule {
                provider: access.local,
                service: Service::Files,
                previous: None,
                rule,
            }
        };
        let revoke = async {
            staged.notified().await;
            read_and_revoke(&policy, peer).await;
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(policy.apply(grant), revoke)
        })
        .await
        .expect("ordinary policy staging blocked revocation");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed during preparation")
        );
        assert!(policy.services.lock().await.image.records.is_empty());
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let saved = NativeServices::load(&node).await.unwrap();
        let access = saved.access_shared(&node).unwrap();
        assert!(!access.member(peer));
        assert!(access.ledger.records().is_empty());
        node.close().await;
    }

    #[tokio::test]
    async fn set_receive_dir_allows_revocation_and_never_replays_a_stale_enable() {
        use crate::windows_service::collab_files::TestFileSession;

        let dir = tempfile::tempdir().unwrap();
        let peer = SigningKey::generate().verifying_key();
        let (policy, _) = stream_policy(dir.path(), &[peer]).await;
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let (hub, session) = TestFileSession::paused_receiver(
            dir.path().to_owned(),
            entered.clone(),
            resume.clone(),
        )
        .await;
        policy
            .files
            .set_external_backend(hub.into_native_file_transfer_backend());
        let target = dir.path().join("inbox");
        std::fs::create_dir(&target).unwrap();
        let enable = policy.enable_file_receiver(
            crate::native_file_transfer::ReceiveDirectory::Fixed(target.clone()),
        );
        let revoke = async {
            entered.notified().await;
            assert!(!policy.files.configured_enabled());
            read_and_revoke(&policy, peer).await;
            // A replay would need a second companion reply.
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(enable, revoke)
        })
        .await
        .expect("SetReceiveDir blocked revocation or was replayed");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed during preparation")
        );
        assert_eq!(hub.receive_dir().unwrap(), Some(target));
        assert!(!policy.files.configured_enabled());
        session.stop().await;
        policy.files.close().await;
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let saved = NativeServices::load(&node).await.unwrap();
        let access = saved.access_shared(&node).unwrap();
        assert!(!access.member(peer));
        assert!(
            access
                .ledger
                .declaration(access.local, Service::Files)
                .is_none()
        );
        node.close().await;
    }

    #[tokio::test]
    async fn disable_supersedes_an_enable_after_directory_setup_before_publish() {
        let dir = tempfile::tempdir().unwrap();
        let (policy, _) = stream_policy(dir.path(), &[]).await;
        let staged = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        policy.services.lock().await.fault = CommitFault::Staged(staged.clone(), resume.clone());
        let enable = policy.enable_file_receiver(
            crate::native_file_transfer::ReceiveDirectory::Fixed(dir.path().join("inbox")),
        );
        let disable = async {
            staged.notified().await;
            assert!(policy.files.configured_enabled());
            let disable = policy.disable_file_receiver();
            tokio::pin!(disable);
            assert!(futures_util::poll!(disable.as_mut()).is_pending());
            assert!(!policy.files.configured_enabled());
            resume.notify_one();
            disable.await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(enable, disable)
        })
        .await
        .expect("disable could not invalidate a staged enable");
        assert!(result.unwrap_err().to_string().contains("superseded"));
        assert!(!policy.files.enabled());
        policy.files.close().await;
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let saved = NativeServices::load(&node).await.unwrap();
        let access = saved.access_shared(&node).unwrap();
        assert_eq!(access.ledger.records().len(), 1);
        assert!(
            !access
                .ledger
                .declaration(access.local, Service::Files)
                .unwrap()
                .enabled
        );
        node.close().await;
    }

    #[tokio::test]
    async fn load_verifies_service_originals_against_the_committed_management_view() {
        let directory = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(
            NativeFiles::open(
                node.admission_gate().clone(),
                crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
                &node.directory,
                None,
            )
            .unwrap(),
        );
        services
            .apply(
                &node,
                &files,
                ServiceAction::Declare {
                    provider: node.node_key.verifying_key(),
                    service: Service::Files,
                    previous: None,
                    capable: true,
                    enabled: true,
                },
            )
            .await
            .unwrap();
        let reads = node.store.original_read_queries.load(Ordering::Relaxed);
        let reopened = NativeServices::load(&node).await.unwrap();
        assert_eq!(reopened.image.records, services.image.records);
        assert!(
            reopened
                .access_shared(&node)
                .unwrap()
                .ledger
                .declaration(node.node_key.verifying_key(), Service::Files)
                .unwrap()
                .enabled
        );
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            reads
        );
        let mut altered = services.image.records.clone();
        altered[0][50] ^= 1; // Alter the signed header, leaving valid JSON storage.
        crate::native_files::write_private_atomic(
            &services.path,
            &serde_json::to_vec(&altered).unwrap(),
        )
        .unwrap();
        assert!(
            NativeServices::load(&node).await.is_err(),
            "a warm management view must not authenticate altered service originals"
        );
        node.close().await;
    }

    fn signed_membership_change(
        node: &NativeNetwork,
        member: VerifyingKey,
        remove: bool,
    ) -> (Vec<u8>, Option<Vec<u8>>) {
        let body = vec![13; 1024 * 1024];
        let header = Header::<ManagementExtension>::builder().body(&body).build(
            &node.node_key,
            ManagementExtension {
                version: 1,
                log_id: rand::random(),
                group: GroupsExtensionArgs {
                    group_id: node.anchor.root,
                    dependencies: node.store.tips(),
                    action: if remove {
                        GroupAction::Remove {
                            member: GroupMember::Individual(member),
                        }
                    } else {
                        GroupAction::Add {
                            member: GroupMember::Individual(member),
                            access: Access::read(),
                        }
                    },
                },
            },
        );
        (header.encode(), Some(body))
    }

    async fn member_record(node: &mut NativeNetwork, member: VerifyingKey, remove: bool) {
        let (header, body) = signed_membership_change(node, member, remove);
        node.ingest_management_record(&header, body.as_deref())
            .await
            .unwrap();
    }

    async fn stream_policy(
        directory: &std::path::Path,
        peers: &[VerifyingKey],
    ) -> (PolicyCommits, Arc<crate::desktop_stream::Provider>) {
        let mut node = NativeNetwork::create(directory.join("node")).await.unwrap();
        for &peer in peers {
            member_record(&mut node, peer, false).await;
        }
        let stream = Arc::new(crate::desktop_stream::Provider::default());
        let mut services = NativeServices::load(&node).await.unwrap();
        services.desktop_stream = Some(Arc::downgrade(&stream));
        let files = Arc::new(
            NativeFiles::open(
                node.admission_gate().clone(),
                crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
                &node.directory,
                None,
            )
            .unwrap(),
        );
        let policy = PolicyCommits::new(
            &Arc::new(Mutex::new(node)),
            &Arc::new(Mutex::new(services)),
            &files,
        );
        (policy, stream)
    }

    fn stream_rule(access: &ServiceAccess, peer: VerifyingKey, allow: bool) -> ServiceAction {
        let service = Service::DesktopStream;
        let current = access.ledger.rule(access.local, service);
        let mut rule = current.rule;
        rule.set_peer_allowed(peer, allow);
        ServiceAction::SetRule {
            provider: access.local,
            service,
            previous: current.revision,
            rule,
        }
    }

    #[tokio::test]
    async fn concurrent_stream_edits_keep_both_grants_and_failed_revoke_never_publishes() {
        let directory = tempfile::tempdir().unwrap();
        let a = SigningKey::generate().verifying_key();
        let b = SigningKey::generate().verifying_key();
        let (policy, stream) = stream_policy(directory.path(), &[a, b]).await;
        let grant = |peer| {
            policy.commit_desktop_stream(
                move |access| Ok((Some(stream_rule(access, peer, true)), ())),
                |_, _| (),
            )
        };
        let (first, second) = tokio::join!(grant(a), grant(b));
        first.unwrap();
        second.unwrap();
        assert_eq!(stream.status(|_| None).allowed, [a, b].into());
        let notify = Arc::new(Notify::new());
        let path = {
            let mut services = policy.services.lock().await;
            services.set_service_sync_notify(notify.clone());
            services.fault = CommitFault::BeforeWrite;
            services.path.clone()
        };
        let before = PolicyImage::read(&path).unwrap().records;
        assert_eq!(before.len(), 2);
        let failed: Result<(), ClientError> = policy
            .commit_desktop_stream(
                |access| Ok((Some(stream_rule(access, a, false)), ())),
                |_, _| panic!("failed save ran the host hook"),
            )
            .await;
        assert!(failed.unwrap_err().is::<std::io::Error>());
        assert!(futures_util::poll!(Box::pin(notify.notified())).is_pending());
        assert_eq!(PolicyImage::read(&path).unwrap().records, before);
        assert_eq!(policy.services.lock().await.image.records, before);
        assert_eq!(stream.status(|_| None).allowed, [a, b].into());

        policy.services.lock().await.fault = CommitFault::DirectorySync;
        policy
            .commit_desktop_stream(
                |access| Ok((Some(stream_rule(access, a, false)), ())),
                |_, _| assert_eq!(stream.status(|_| None).allowed, [b].into()),
            )
            .await
            .unwrap();
        assert!(futures_util::poll!(Box::pin(notify.notified())).is_ready());
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let saved = NativeServices::load(&node).await.unwrap();
        let rule = saved
            .access_shared(&node)
            .unwrap()
            .ledger
            .rule(node.node_key.verifying_key(), Service::DesktopStream);
        assert_eq!(rule.rule.allowed, [b].into());
        node.close().await;
    }

    #[tokio::test]
    async fn clipboard_host_starts_only_after_its_declaration_is_saved() {
        let directory = tempfile::tempdir().unwrap();
        let (policy, _) = stream_policy(directory.path(), &[]).await;
        let path = {
            let mut services = policy.services.lock().await;
            std::mem::replace(&mut services.path, directory.path().join("missing/records"))
        };
        let error = policy
            .commit_clipboard(true, true, || panic!("started an unsaved host"))
            .await
            .unwrap_err();
        assert!(error.is::<std::io::Error>());
        assert!(policy.services.lock().await.image.records.is_empty());
        policy.services.lock().await.path = path.clone();
        let mut started = false;
        policy
            .commit_clipboard(true, true, || {
                assert_eq!(PolicyImage::read(&path).unwrap().records.len(), 1);
                started = true;
            })
            .await
            .unwrap();
        assert!(started);
        Arc::into_inner(policy.node)
            .unwrap()
            .into_inner()
            .close()
            .await;
    }

    #[derive(Default)]
    struct CaptureProbe(std::sync::atomic::AtomicBool);

    impl DesktopHost for CaptureProbe {
        fn interactive(&self) -> bool {
            true
        }
        fn capture(&self, enabled: bool) {
            self.0.store(enabled, Ordering::SeqCst);
        }
        fn monitors(&self) -> std::io::Result<Vec<Rect>> {
            Ok(Vec::new())
        }
        fn cursor(&self) -> std::io::Result<Point> {
            unreachable!()
        }
        fn route(&self, _: u64, _: FocusStop, _: bool) -> bool {
            unreachable!()
        }
        fn held_input(&self) -> (std::time::Instant, HeldInput) {
            unreachable!()
        }
        fn receive_route(&self, _: u64, _: FocusStop) -> bool {
            unreachable!()
        }
        fn resume_local(&self, _: u64) {
            unreachable!()
        }
        fn place(&self, _: Point) -> std::io::Result<()> {
            unreachable!()
        }
        fn inject(&self, _: Input) -> std::io::Result<()> {
            unreachable!()
        }
        fn release(&self, _: Input) {
            unreachable!()
        }
    }

    fn input_host(directory: &std::path::Path) -> (Arc<NativeDesktopInput>, Arc<CaptureProbe>) {
        let input = NativeDesktopInput::open(directory.join("desktop-input.json")).unwrap();
        let host = Arc::new(CaptureProbe::default());
        input.attach_test_host(host.clone());
        (input, host)
    }

    async fn assert_input_policy(node: &NativeNetwork, enabled: bool) {
        let saved = NativeServices::load(node).await.unwrap();
        let snapshot = saved.snapshot(node).await.unwrap();
        let (_, ledger) = snapshot.verify(node.anchor).unwrap();
        let declaration = ledger
            .declaration(node.node_key.verifying_key(), Service::DesktopInput)
            .unwrap();
        assert_eq!((declaration.capable, declaration.enabled), (true, enabled));
        let (input, host) = input_host(&node.directory);
        input.enforce_access(&saved.access(node).await.unwrap());
        assert_eq!(input.provider_status(), (true, enabled, enabled));
        assert_eq!(host.0.load(Ordering::SeqCst), enabled);
    }

    #[tokio::test]
    async fn input_and_signed_declaration_share_one_decision_through_restart_and_backup() {
        use futures_util::FutureExt;
        let dir = tempfile::tempdir().unwrap();
        let (policy, _) = stream_policy(dir.path(), &[]).await;
        let path = dir.path().join("node");
        let (input, host) = input_host(&path);
        policy.services.lock().await.desktop_input = Some(Arc::downgrade(&input));
        policy
            .commit_desktop_input(&input, Some(false))
            .await
            .unwrap();
        policy.services.lock().await.fault = CommitFault::BeforeWrite;
        let error = policy
            .commit_desktop_input(&input, Some(true))
            .await
            .unwrap_err();
        assert!(error.is::<std::io::Error>());
        assert!(!host.0.load(Ordering::SeqCst));
        {
            let node = policy.node.lock().await;
            assert_input_policy(&node, false).await;
        }

        for (fault, enabled) in [
            (CommitFault::LostReply, true),
            (CommitFault::DirectorySync, false),
        ] {
            policy.services.lock().await.fault = fault;
            policy
                .commit_desktop_input(&input, Some(enabled))
                .await
                .unwrap();
            assert_eq!(host.0.load(Ordering::SeqCst), enabled);
            let node = policy.node.lock().await;
            let live = policy.services.lock().await.access_shared(&node).unwrap();
            assert_eq!(
                live.ledger
                    .declaration(live.local, Service::DesktopInput)
                    .unwrap()
                    .enabled,
                enabled
            );
            assert_input_policy(&node, enabled).await;
        }

        policy.services.lock().await.fault = CommitFault::BeforePublish;
        let interrupted =
            std::panic::AssertUnwindSafe(policy.commit_desktop_input(&input, Some(true)))
                .catch_unwind()
                .await;
        assert!(interrupted.is_err());
        assert!(!host.0.load(Ordering::SeqCst));
        drop(input);
        Arc::into_inner(policy.node)
            .unwrap()
            .into_inner()
            .close()
            .await;
        let node = NativeNetwork::open(&path).await.unwrap();
        assert_input_policy(&node, true).await;
        let backup = dir.path().join("backup");
        node.create_backup(&backup).await.unwrap();
        let restored = NativeNetwork::restore_backup(&backup, dir.path().join("restored"))
            .await
            .unwrap();
        assert_input_policy(&restored, true).await;
        restored.close().await;
    }

    #[tokio::test]
    async fn stale_remote_rule_edit_cannot_rebase_over_another_peer() {
        let directory = tempfile::tempdir().unwrap();
        let provider = SigningKey::generate().verifying_key();
        let peer = SigningKey::generate().verifying_key();
        let (policy, _) = stream_policy(directory.path(), &[provider, peer]).await;
        let service = Service::Files;
        let stale = {
            let tx = PolicyWrite::lock(&policy).await;
            let access = tx.access().unwrap();
            access
                .ledger
                .edit_rule(
                    provider,
                    service,
                    None,
                    crate::service_policy::RuleTarget::Peer(access.local),
                    true,
                )
                .unwrap()
        };
        let saved = policy
            .apply(ServiceAction::SetRule {
                provider,
                service,
                previous: None,
                rule: ServiceRule {
                    allowed: [peer].into(),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let error = policy.apply(stale).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<crate::service_policy::PolicyError>(),
            Some(crate::service_policy::PolicyError::StaleRevision)
        ));
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let reopened = NativeServices::load(&node).await.unwrap();
        let access = reopened.access_shared(&node).unwrap();
        let current = access.ledger.rule(provider, service);
        assert_eq!(current.revision, Some(saved));
        assert_eq!(current.rule.allowed, [peer].into());
        node.close().await;
    }

    #[tokio::test]
    async fn disabled_stream_remains_supported_without_a_running_host() {
        let directory = tempfile::tempdir().unwrap();
        let client = crate::native_pairing::test_delivery::issuer(&directory.path().join("node"))
            .await
            .unwrap();
        let service = Service::DesktopStream;
        let snapshot = client.local_service_snapshot(true, false).await.unwrap();
        let access = snapshot.access;
        let enable = access.declaration_change(service, true, true).unwrap();
        client.runtime().policy.apply(enable).await.unwrap();
        client
            .set_desktop_stream_host_enabled(false, None)
            .await
            .unwrap();
        let off = client.local_service_snapshot(true, false).await.unwrap();
        let state = off.state(service).unwrap();
        assert!(state.supported);
        assert!(!state.configured && !state.active);
        let saved = off
            .access
            .current_declaration(off.access.local, service)
            .unwrap();
        assert!(saved.capable && !saved.enabled);

        let unsupported = off
            .access
            .declaration_change(service, false, false)
            .unwrap();
        client.runtime().policy.apply(unsupported).await.unwrap();
        let absent = client.local_service_snapshot(true, false).await.unwrap();
        let state = absent.state(service).unwrap();
        assert!(!state.supported && !state.configured && !state.active);
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn unverified_stream_commit_cannot_start_the_host_or_overwrite_the_decision() {
        let dir = tempfile::tempdir().unwrap();
        let (policy, stream) = stream_policy(dir.path(), &[]).await;
        policy.services.lock().await.fault = CommitFault::Unreadable;
        let failed: Result<(), ClientError> = policy
            .commit_desktop_stream(
                |access| {
                    Ok((
                        access.declaration_change(Service::DesktopStream, true, true),
                        (),
                    ))
                },
                |_, _| panic!("unverified switch started capture"),
            )
            .await;
        assert!(failed.unwrap_err().to_string().contains("unconfirmed"));
        assert!(!stream.persisted_enabled());
        assert!(
            policy
                .commit_clipboard(true, true, || panic!("overwrote an unverified decision"))
                .await
                .is_err()
        );
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let saved = NativeServices::load(&node).await.unwrap();
        let access = saved.access_shared(&node).unwrap();
        stream.enforce_access(&access);
        assert!(stream.persisted_enabled());
        assert_eq!(access.ledger.records().len(), 1);
        node.close().await;
    }

    #[tokio::test]
    async fn staged_stream_grant_cannot_overwrite_a_concurrent_membership_removal() {
        let dir = tempfile::tempdir().unwrap();
        let peer = SigningKey::generate().verifying_key();
        let (policy, stream) = stream_policy(dir.path(), &[peer]).await;
        let staged = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        policy.services.lock().await.fault = CommitFault::Staged(staged.clone(), resume.clone());

        let grant = policy.commit_desktop_stream(
            |access| {
                if !access.member(peer) {
                    return Err("removed during staging".into());
                }
                Ok((Some(stream_rule(access, peer, true)), ()))
            },
            |_, _| panic!("published grant for removed member"),
        );
        let remove = async {
            staged.notified().await;
            policy
                .update_membership(async |node| {
                    member_record(node, peer, true).await;
                    Ok(())
                })
                .await
                .unwrap();
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(grant, remove)
        })
        .await
        .expect("staging must not block membership revocation");
        assert_eq!(result.unwrap_err().to_string(), "removed during staging");
        assert!(stream.status(|_| None).allowed.is_empty());
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let saved = NativeServices::load(&node).await.unwrap();
        let access = saved.access_shared(&node).unwrap();
        assert!(!access.member(peer));
        assert!(access.ledger.records().is_empty());
        node.close().await;
    }

    #[tokio::test]
    async fn remote_removal_reprojects_even_if_the_accompanying_policy_save_fails() {
        let directory = tempfile::tempdir().unwrap();
        let peer = SigningKey::generate().verifying_key();
        let (policy, stream) = stream_policy(directory.path(), &[peer]).await;
        policy
            .commit_desktop_stream(
                |access| Ok((Some(stream_rule(access, peer, true)), ())),
                |_, _| (),
            )
            .await
            .unwrap();
        assert!(stream.status(|_| None).allowed.contains(&peer));
        let bundle = {
            let node = policy.node.lock().await;
            let mut services = policy.services.lock().await;
            let mut bundle = services.snapshot(&node).await.unwrap();
            let access = services.access_shared(&node).unwrap();
            let change = access
                .declaration_change(Service::Files, true, true)
                .unwrap();
            bundle.services.push(
                access
                    .ledger
                    .author(node.anchor, &access.auth, &node.node_key, change)
                    .unwrap(),
            );
            bundle
                .management
                .push(signed_membership_change(&node, peer, true));
            services.path = directory.path().join("missing/records");
            bundle
        };
        let error = policy
            .commit(async |tx| tx.merge(bundle).await.map(drop))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(stream.status(|_| None).allowed.is_empty());
        let node = Arc::into_inner(policy.node).unwrap().into_inner();
        let access = policy.services.lock().await.access_shared(&node).unwrap();
        assert!(!access.member(peer));
        assert_eq!(access.ledger.records().len(), 1);
        assert!(
            access
                .ledger
                .declaration(access.local, Service::Files)
                .is_none()
        );
        node.close().await;
    }

    #[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
    struct CommandView {
        command: ServiceAction,
    }

    #[tokio::test]
    async fn mixed_sync_persists_the_admitted_deny_and_its_provider_receipt() {
        use miocube_core::virtual_network::acl_conntrack::VnRuleEffect;
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let peer = SigningKey::generate().verifying_key();
        member_record(&mut node, peer, false).await;
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(
            NativeFiles::open(
                node.admission_gate().clone(),
                crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
                &node.directory,
                None,
            )
            .unwrap(),
        );
        let access = services.access_shared(&node).unwrap();
        let deny = access
            .sign_set_virtual_ip_rule(
                &node.node_key,
                access.local,
                peer,
                Default::default(),
                Some(VnRuleEffect::Deny),
            )
            .unwrap();
        let id = Hash::digest(&deny);
        let mut bundle = services.snapshot(&node).await.unwrap();
        bundle.services.extend([deny.clone(), vec![0xff]]);
        assert!(services.merge(&mut node, &files, bundle).await.is_err());

        let reopened = NativeServices::load(&node).await.unwrap();
        let outgoing = reopened.snapshot(&node).await.unwrap();
        outgoing.verify(node.anchor).unwrap();
        assert!(outgoing.services.contains(&deny));
        assert!(outgoing.services.iter().any(|bytes| {
            let header = Header::<CommandView>::decode(bytes).unwrap();
            header.verifying_key == access.local && matches!(
                header.extensions.command, ServiceAction::RevocationReceipt { provider, revocation }
                    if provider == access.local && revocation == id
            )
        }));
        services
            .merge(&mut node, &files, outgoing.clone())
            .await
            .unwrap();
        assert_eq!(services.image.records, outgoing.services);
        node.close().await;
    }

    #[tokio::test]
    async fn management_snapshot_reuses_the_exact_revision_without_services_or_names() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let before = node.store.original_read_queries.load(Ordering::Relaxed);
        let first = services
            .member_sync(&node, MemberSyncMode::Management)
            .await
            .unwrap();
        assert!(first.bundle.services.is_empty());
        assert!(first.device_names.is_empty());
        let again = services
            .member_sync(&node, MemberSyncMode::Management)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            before + 1
        );
        member_record(&mut node, SigningKey::generate().verifying_key(), false).await;
        let next = services
            .member_sync(&node, MemberSyncMode::Management)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &next));
        assert_eq!(
            next.bundle.management.len(),
            first.bundle.management.len() + 1
        );
        node.refresh_system_device_name(Some("New name")).unwrap();
        let local = node.node_key.verifying_key();
        let names = services
            .member_sync(&node, MemberSyncMode::Names)
            .await
            .unwrap();
        assert_eq!(names.device_names.name(local), Some("New name"));
        assert!(names.bundle.services.is_empty());
        assert_eq!(names.bundle.management, next.bundle.management);
        let management = services
            .member_sync(&node, MemberSyncMode::Management)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&management, &next));
        assert!(management.device_names.is_empty());
        node.close().await;
    }

    #[tokio::test]
    async fn shared_access_avoids_original_reads_and_tracks_policy_and_membership() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let peer = SigningKey::generate().verifying_key();
        member_record(&mut node, peer, false).await;
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(
            NativeFiles::open(
                node.admission_gate().clone(),
                crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
                &node.directory,
                None,
            )
            .unwrap(),
        );
        let local = node.node_key.verifying_key();
        let initial = services.access_shared(&node).unwrap();
        assert!(initial.member(peer));
        assert!(
            !initial.can_receive(peer),
            "membership alone cannot grant file access"
        );
        let granted = services
            .apply(
                &node,
                &files,
                ServiceAction::SetRule {
                    provider: local,
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        allowed: [peer].into(),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        let warm = services.access_shared(&node).unwrap();
        assert!(warm.can_receive(peer));

        let before = node.store.original_read_queries.load(Ordering::Relaxed);
        for _ in 0..4 {
            // The former access path, retained for actual outbound bundles.
            services
                .snapshot(&node)
                .await
                .unwrap()
                .verify(node.anchor)
                .unwrap();
        }
        let former = node.store.original_read_queries.load(Ordering::Relaxed) - before;
        assert_eq!(former, 4);
        let before = node.store.original_read_queries.load(Ordering::Relaxed);
        for _ in 0..128 {
            let current = services.access_shared(&node).unwrap();
            assert!(
                Arc::ptr_eq(&warm, &current),
                "polling must not clone the authorization graph"
            );
            assert!(current.can_receive(peer));
        }
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            before
        );

        services
            .apply(
                &node,
                &files,
                ServiceAction::SetRule {
                    provider: warm.local,
                    service: Service::Files,
                    previous: Some(granted),
                    rule: ServiceRule {
                        allowed: [peer].into(),
                        denied: [peer].into(),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        let denied = services.access_shared(&node).unwrap();
        assert!(!Arc::ptr_eq(&warm, &denied));
        assert!(!denied.can_receive(peer));
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            before
        );
        member_record(&mut node, peer, true).await;
        // The public ingest operation independently reads back its committed
        // original. Count projection reads after that write has completed.
        let after_commit = node.store.original_read_queries.load(Ordering::Relaxed);
        let removed = services.access_shared(&node).unwrap();
        assert!(!Arc::ptr_eq(&denied, &removed));
        assert!(!removed.member(peer));
        assert!(denied.member(peer), "previous snapshots remain immutable");
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            after_commit
        );
        eprintln!(
            "SERVICE_PROJECTION former_polls=4 original_queries={former} shared_polls=128 original_queries=0 shared_graph=true policy_and_membership_invalidate=true"
        );
        node.close().await;
    }

    #[tokio::test]
    async fn shared_access_keeps_guest_expiry_live_without_rebuilding_history() {
        let directory = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(
            NativeFiles::open(
                node.admission_gate().clone(),
                crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
                &node.directory,
                None,
            )
            .unwrap(),
        );
        let local = node.node_key.verifying_key();
        let guest = SigningKey::generate().verifying_key();
        services
            .apply(
                &node,
                &files,
                ServiceAction::SetRule {
                    provider: local,
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        guests: true,
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        let created = crate::service_policy::now();
        let expires = created + 2;
        let invitation = services
            .apply(
                &node,
                &files,
                ServiceAction::InviteGuest {
                    provider: local,
                    service: Service::Files,
                    token_hash: Hash::digest([17; 32]),
                    created,
                    expires,
                },
            )
            .await
            .unwrap();
        services
            .apply(
                &node,
                &files,
                ServiceAction::BindGuest { invitation, guest },
            )
            .await
            .unwrap();
        let live = services.access_shared(&node).unwrap();
        assert!(live.can_receive(guest));
        assert!(!services.access_refresh_due(&node));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while crate::service_policy::now() < expires {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let expired = services.access_shared(&node).unwrap();
        assert!(Arc::ptr_eq(&live, &expired));
        assert!(!expired.can_receive(guest));
        assert!(services.access_refresh_due(&node));
        services.refresh_access(&node, &files).await.unwrap();
        assert!(!services.access_refresh_due(&node));
        services
            .apply(&node, &files, ServiceAction::EndGuest { invitation })
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(
            &expired,
            &services.access_shared(&node).unwrap()
        ));
        node.close().await;
    }

    #[tokio::test]
    async fn equal_record_counts_do_not_reuse_another_networks_authorization() {
        let directory = tempfile::tempdir().unwrap();
        let source = NativeNetwork::create(directory.path().join("source"))
            .await
            .unwrap();
        let destination = NativeNetwork::create(directory.path().join("destination"))
            .await
            .unwrap();
        assert_eq!(
            source.store.applied_count(),
            destination.store.applied_count()
        );
        let services = NativeServices::load(&source).await.unwrap();
        let first = services.access_shared(&source).unwrap();
        let second = services.access_shared(&destination).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.local, destination.node_key.verifying_key());
        assert!(!second.member(first.local));
        source.close().await;
        destination.close().await;
    }
}

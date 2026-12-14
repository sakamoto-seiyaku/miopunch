//! The native host keeps one endpoint registered for this device while a
//! separately persisted destination proves admission and a member data path.
use crate::native_client::NativeInvitationExt;
use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use iroh::{EndpointAddr, EndpointId};
use p2panda_core::SigningKey;
use tokio::{
    sync::{Mutex, Notify, mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    admission_gate::{ADMISSION_REQUEST_ALPN, PRECODE_REQUEST_ALPN, ProtocolScope},
    admission_progress::{AdmissionAttempt, ApplicationProgress},
    connection_coordinator::MEMBER_ALPN,
    control_protocol::AuthenticatedControl,
    device_protocol::DEPARTURE_ALPN,
    management_auth::NetworkAnchor,
    manual_admission::{AdmissionStage, ManualExchange},
    native_client::{
        ClientError, ClientInvitation, NativeClient, NativeClientRuntime, NativeHostCapabilities,
    },
    native_device_management::{
        commit_migration_departure, deliver_migration_departure, migration_departure,
    },
    native_network::NativeNetwork,
    network_migration::{
        MigrationPhase, client_invitation, committed_switch, confirm_client_invitation,
        copy_member_relay_choice, mark_switched, mark_target_validated, recover_client_restart,
        restart_client_invitation, target_directory, target_validated,
    },
    precode_policy::MigrationRedemption,
    recovery_card::RecoveryCard,
    resources::ResourceEndpoint,
    state_observation::StateChanges,
};

const RETRY: Duration = Duration::from_millis(500);

pub use crate::migration_progress::SourceExit;

/// Only a committed client migration moves the active node. The host still
/// leases and reopens the profile, even when the target owns the pause.
pub(crate) fn active_node_directory(profile: &Path) -> Result<PathBuf, ClientError> {
    let restarting = marker_present(&profile.join("migration.restart"))?;
    let has_invitation = restarting || marker_present(&profile.join("migration.invitation"))?;
    marker_present(&profile.join("migration.switched"))?;
    marker_present(&profile.join("migration.validated"))?;
    let invitation = client_invitation(profile)?;
    if !committed_switch(profile)? {
        if (target_validated(profile)? || has_invitation) && invitation.is_none() {
            return Err("migration has no valid client invitation".into());
        }
        return Ok(profile.to_owned());
    }
    if restarting || invitation.is_none() {
        return Err("committed migration requires a stable client invitation".into());
    }
    let target = target_directory(profile);
    if !target.symlink_metadata()?.is_dir() {
        return Err("invalid migration target directory".into());
    }
    Ok(target)
}

// A dangling link is not an absent marker. Reject non-files before reading
// so that a damaged lifecycle marker can never select a different node.
pub(crate) fn marker_present(path: &Path) -> Result<bool, ClientError> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(format!("unsafe marker: {}", path.display()).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Verified progress for the migration explicitly confirmed on this device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeMigrationProgress {
    pub source: NetworkAnchor,
    pub destination: NetworkAnchor,
    pub phase: MigrationPhase,
    pub admission: Option<AdmissionAttempt>,
    pub switched: bool,
    pub source_exit: SourceExit,
}

impl NativeMigrationProgress {
    pub(crate) fn preparation_ended(&self) -> bool {
        !self.switched
            && self
                .admission
                .is_some_and(|attempt| attempt.progress == ApplicationProgress::Rejected)
    }

    pub(crate) fn public_json(&self) -> serde_json::Value {
        serde_json::json!({
            "source": self.source,
            "destination": self.destination,
            "phase": self.phase,
            "admission": self.admission.map(|admission| admission.public_json()),
            "switched": self.switched,
            "source_exit": self.source_exit,
            "replacement_readiness": self.source_exit.replacement_readiness(
                self.switched, self.preparation_ended()
            ),
        })
    }
}

struct Renewal {
    invitation: ClientInvitation,
    reply: oneshot::Sender<Result<NativeMigrationProgress, ClientError>>,
}

pub(crate) struct MigrationDriver {
    renew: RwLock<Option<mpsc::Sender<Renewal>>>,
    renew_wake: Notify,
    pub(crate) changes: StateChanges,
    pub(crate) cancel: CancellationToken,
    pub(crate) transition: Mutex<()>,
    bind: Ipv4Addr,
    active: RwLock<ActiveNetwork>,
    source: RwLock<Option<Arc<Mutex<NativeNetwork>>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    exit_wake: Notify,
    #[cfg(feature = "replica-test-hooks")]
    target_checkpoint: std::sync::Mutex<Option<fn(crate::management_store::RecordCheckpoint)>>,
}

struct ActiveNetwork {
    runtime: Arc<NativeClientRuntime>,
    progress: Option<NativeMigrationProgress>,
}

impl MigrationDriver {
    pub(crate) fn new(changes: StateChanges, bind: Ipv4Addr, runtime: NativeClientRuntime) -> Self {
        Self {
            changes,
            bind,
            cancel: CancellationToken::new(),
            transition: Mutex::new(()),
            active: RwLock::new(ActiveNetwork {
                runtime: Arc::new(runtime),
                progress: None,
            }),
            source: RwLock::new(None),
            worker: Mutex::new(None),
            renew: RwLock::new(None),
            renew_wake: Notify::new(),
            exit_wake: Notify::new(),
            #[cfg(feature = "replica-test-hooks")]
            target_checkpoint: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn completed_runtime(&self) -> Arc<NativeClientRuntime> {
        self.active
            .read()
            .expect("active migration runtime")
            .runtime
            .clone()
    }

    pub(crate) fn into_runtime(self) -> Arc<NativeClientRuntime> {
        self.active
            .into_inner()
            .expect("active migration runtime")
            .runtime
    }

    pub(crate) fn progress(&self) -> Option<NativeMigrationProgress> {
        self.active
            .read()
            .expect("active migration runtime")
            .progress
            .clone()
    }

    fn publish(&self, progress: NativeMigrationProgress) {
        let mut active = self.active.write().expect("active migration runtime");
        if active.progress.as_ref() != Some(&progress) {
            active.progress = Some(progress);
            self.changes.publish();
        }
    }

    fn install_runtime(
        &self,
        runtime: NativeClientRuntime,
        host: &RwLock<NativeHostCapabilities>,
        startup: &NativeHostCapabilities,
        switched: Option<NativeMigrationProgress>,
    ) {
        // Serialize publication with synchronous mode changes on the client.
        let current = host.read().expect("native host capabilities");
        let mut active = self.active.write().expect("active migration runtime");
        if current.windows_service != startup.windows_service {
            runtime
                .virtual_network
                .set_service_mode(current.windows_service);
        }
        active.runtime = Arc::new(runtime);
        if let Some(progress) = switched {
            active.progress = Some(progress);
            self.changes.publish();
        }
    }

    pub(crate) async fn stop(&self) -> Result<(), ClientError> {
        self.cancel.cancel();
        self.exit_wake.notify_waiters();
        if let Some(worker) = self.worker.lock().await.take() {
            worker.await?;
        }
        let active_node = self.completed_runtime().node.clone();
        let source = self.source.write().expect("migration source").take();
        if let Some(source) = source
            && !Arc::ptr_eq(&source, &active_node)
        {
            match Arc::try_unwrap(source) {
                Ok(source) => source.into_inner().close().await,
                Err(source) => {
                    let pool = source.lock().await.store.pool.clone();
                    crate::sqlite_shutdown::close(&pool).await;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn reopen(
        path: &Path,
        bind: Ipv4Addr,
        invitation: ClientInvitation,
        host: NativeHostCapabilities,
    ) -> Result<NativeClient, ClientError> {
        let active = active_node_directory(path)?;
        check_activation(&active)?;
        recover_client_restart(path)?;
        let mut source = NativeNetwork::open_migration_context(path).await?;
        let mut progress = progress_for(&source, &invitation)?;
        if active != path {
            let target = open_target(&source, &invitation, Some(active)).await?;
            crate::native_device_management::recover_saved_departure(&mut source).await?;
            restrict_source(&source);
            update_target_progress(&target, &mut progress).await?;
            update_exit_progress(&source, &mut progress)?;
            let client = NativeClient::start_with_host(target, bind, host).await?;
            client
                .migration
                .install_source(Arc::new(Mutex::new(source)));
            client.migration.publish(progress.clone());
            let driver = client.migration.clone();
            let runtime = client.runtime();
            *client.migration.worker.lock().await = Some(tokio::spawn(async move {
                driver
                    .finish_source_exit(&runtime.resources, progress)
                    .await;
            }));
            return Ok(client);
        }

        // Reopen old business even if creating or contacting the target will
        // have to be retried. Read any existing durable progress before ready.
        if target_directory(path).exists() {
            let recovered = async {
                let target = open_target(&source, &invitation, None).await?;
                let result = update_target_progress(&target, &mut progress).await;
                target.close().await;
                result
            }
            .await;
            if let Err(error) = recovered {
                eprintln!("native migration could not recover destination progress: {error}");
            }
        }
        let client = NativeClient::start_with_host(source, bind, host).await?;
        client.start_migration_worker(invitation, progress).await;
        Ok(client)
    }

    fn source(&self) -> Option<Arc<Mutex<NativeNetwork>>> {
        self.source.read().expect("migration source").clone()
    }

    fn install_source(&self, source: Arc<Mutex<NativeNetwork>>) {
        let mut slot = self.source.write().expect("migration source");
        if let Some(existing) = slot.as_ref() {
            assert!(Arc::ptr_eq(existing, &source), "migration source changed");
        } else {
            *slot = Some(source);
        }
    }

    async fn prepare(
        &self,
        host: &RwLock<NativeHostCapabilities>,
        invitation: &mut ClientInvitation,
        renewals: &mut mpsc::Receiver<Renewal>,
        progress: &mut NativeMigrationProgress,
    ) -> Result<bool, ClientError> {
        let source = self.source().expect("migration source");
        if self.completed_runtime().transport_stopped() {
            let _transition = self.transition.lock().await;
            let directory = source.lock().await.directory.clone();
            match committed_switch(&directory) {
                Ok(false) => self.restore_source(&source, host).await?,
                Ok(true) => {
                    return Err(
                        "migration switch already committed on disk; reopen required".into(),
                    );
                }
                Err(error) => return Err(error.into()),
            }
        }
        let runtime = self.completed_runtime();
        let mut target = {
            let source = source.lock().await;
            // A directory sync failure can leave a newly published invitation
            // visible. Never continue contacting the old issuer from memory.
            *invitation =
                client_invitation(&source.directory)?.ok_or("missing migration invitation")?;
            open_target(&source, invitation, None).await?
        };
        let extra_configuration = runtime
            .resources
            .additional_migration_facilities(target.resource_configuration()?);
        let mut extra = None;
        let mut last_member = None;
        loop {
            update_target_progress(&target, progress).await?;
            self.publish(progress.clone());
            if self.cancel.is_cancelled()
                || progress
                    .admission
                    .is_some_and(|attempt| attempt.progress == ApplicationProgress::Rejected)
            {
                if let Some(resources) = extra.take() {
                    ResourceEndpoint::close(resources).await;
                }
                target.close().await;
                return Ok(true);
            }

            if matches!(
                progress.phase,
                MigrationPhase::Preparing | MigrationPhase::PendingMaterials
            ) {
                if let Ok(renewal) = renewals.try_recv() {
                    let result = async {
                        let seed = target.join.ok_or("missing migration binding")?.request_id;
                        let local = EndpointId::from_bytes(target.status().node_id.as_bytes())?;
                        MigrationRedemption::renew(
                            progress.phase,
                            seed,
                            local,
                            invitation,
                            &renewal.invitation,
                            progress.admission,
                        )?;
                        let source = source.lock().await;
                        crate::network_migration::renew_client_invitation(
                            &source.directory,
                            &renewal.invitation,
                        )?;
                        *invitation = renewal.invitation;
                        select_target_code(&source, &mut target, invitation).await?;
                        update_target_progress(&target, progress).await?;
                        self.publish(progress.clone());
                        Ok::<_, ClientError>(progress.clone())
                    }
                    .await;
                    let _ = renewal.reply.send(result);
                    // Rebind any extra facilities from the newly saved policy.
                    if let Some(resources) = extra.take() {
                        ResourceEndpoint::close(resources).await;
                    }
                    target.close().await;
                    return Ok(false);
                }
            } else {
                renewals.close();
                while let Ok(renewal) = renewals.try_recv() {
                    let _ = renewal
                        .reply
                        .send(Err("migration already received materials".into()));
                }
            }

            if progress.phase == MigrationPhase::Validated {
                if let Some(resources) = extra.take() {
                    ResourceEndpoint::close(resources).await;
                }
                self.switch(&source, &runtime, target, progress, host)
                    .await?;
                return Ok(true);
            }

            if extra.is_none()
                && let Some(configuration) = &extra_configuration
            {
                extra = target
                    .bind_migration_facilities(self.bind, configuration.clone())
                    .await
                    .ok();
            }
            let transports = std::iter::once(runtime.resources.as_ref()).chain(extra.as_ref());
            if target.admission_stage() == AdmissionStage::Complete {
                let mut validated = false;
                if let Some(address) = validation_peer(&target, invitation, &mut last_member) {
                    for transport in transports {
                        if validate_member(transport, &target, address.clone(), &self.cancel)
                            .await
                            .is_ok()
                        {
                            validated = true;
                            break;
                        }
                    }
                }
                if validated {
                    let source = source.lock().await;
                    mark_target_validated(&source.directory)?;
                    continue;
                }
            } else {
                {
                    let source = source.lock().await;
                    target.copy_local_device_name_from(&source)?;
                }
                for transport in transports {
                    if self
                        .receive_target(transport, &mut target, invitation)
                        .await
                        .is_ok()
                    {
                        break;
                    }
                }
            }

            if self.wait_to_retry().await {
                if let Some(resources) = extra.take() {
                    ResourceEndpoint::close(resources).await;
                }
                target.close().await;
                return Ok(true);
            }
        }
    }

    async fn restore_source(
        &self,
        source: &Arc<Mutex<NativeNetwork>>,
        host: &RwLock<NativeHostCapabilities>,
    ) -> Result<(), ClientError> {
        {
            let mut source = source.lock().await;
            check_activation(&source.directory)?;
            source.gate.restrict_lifecycle(None);
            source.resource_configuration_frozen = false;
        }
        let handles = self.completed_runtime().service_handles.clone();
        let startup = host.read().expect("native host capabilities").clone();
        let runtime =
            NativeClientRuntime::start(source.clone(), self.bind, handles, &startup).await?;
        self.install_runtime(runtime, host, &startup, None);
        Ok(())
    }

    async fn switch(
        &self,
        source: &Arc<Mutex<NativeNetwork>>,
        runtime: &NativeClientRuntime,
        mut target: NativeNetwork,
        progress: &mut NativeMigrationProgress,
        host: &RwLock<NativeHostCapabilities>,
    ) -> Result<(), ClientError> {
        let _transition = self.transition.lock().await;
        if self.cancel.is_cancelled() {
            target.close().await;
            return Ok(());
        }
        let mut selected_progress = progress.clone();
        let directory = {
            let mut source = source.lock().await;
            check_activation(&source.directory)?;
            update_exit_progress(&source, &mut selected_progress)?;
            target.copy_local_device_name_from(&source)?;
            copy_member_relay_choice(&source, &target)?;
            #[cfg(target_os = "linux")]
            crate::native_services::NativeServices::copy_linux_receive_folder(
                &source.directory,
                &target.directory,
            )?;
            // A relay edit already holding this node lock wins. An edit
            // queued against the old runtime cannot save after this snapshot.
            source.resource_configuration_frozen = true;
            source.directory.clone()
        };
        let startup = host.read().expect("native host capabilities").clone();
        let prepared = async {
            target.gate.restrict_lifecycle(Some(BTreeSet::new()));
            target.store.changes = self.changes.clone();
            let target = NativeClientRuntime::start_with_bind_handoff(
                Arc::new(Mutex::new(target)),
                self.bind,
                runtime.service_handles.clone(),
                &startup,
                async {
                    if self.cancel.is_cancelled() {
                        return Err("migration closed".into());
                    }
                    source
                        .lock()
                        .await
                        .gate
                        .restrict_lifecycle(Some(BTreeSet::new()));
                    runtime.stop_transport().await
                },
            )
            .await
            .map_err(SwitchFailure::RestoreSource)?;
            let active_gate = target.node.lock().await.gate.clone();
            if let Err(error) = runtime.retire_for_migration().await {
                eprintln!("native migration could not retire a source service: {error}");
            }
            match classify_switch_commit(mark_switched(&directory), || committed_switch(&directory))
            {
                Ok(()) => {}
                Err(SwitchFailure::RestoreSource(error)) => {
                    target
                        .retire_for_migration()
                        .await
                        .map_err(SwitchFailure::RestoreSource)?;
                    return Err(SwitchFailure::RestoreSource(error));
                }
                Err(SwitchFailure::UnknownCommit(error)) => {
                    let _ = target.retire_for_migration().await;
                    return Err(SwitchFailure::UnknownCommit(error));
                }
            }
            // The destination listener already exists. Activate its gate only
            // after confirmed durable publication.
            Ok::<_, SwitchFailure>((target, active_gate))
        }
        .await;
        let (target, active_gate) = match prepared {
            Ok(target) => target,
            Err(SwitchFailure::RestoreSource(error)) => {
                if runtime.transport_stopped() {
                    self.restore_source(source, host).await?;
                } else {
                    source.lock().await.resource_configuration_frozen = false;
                }
                return Err(error);
            }
            Err(SwitchFailure::UnknownCommit(error)) => {
                // Unknown durable commit state: neither activate target nor
                // restore source live business.
                return Err(error);
            }
        };
        active_gate.restrict_lifecycle(None);
        *progress = selected_progress;
        self.install_runtime(target, host, &startup, Some(progress.clone()));
        let source = source.lock().await;
        restrict_source(&source);
        Ok(())
    }

    async fn run(
        self: Arc<Self>,
        host: Arc<RwLock<NativeHostCapabilities>>,
        mut invitation: ClientInvitation,
        mut renewals: mpsc::Receiver<Renewal>,
        mut progress: NativeMigrationProgress,
    ) {
        while !self.cancel.is_cancelled() {
            match self
                .prepare(&host, &mut invitation, &mut renewals, &mut progress)
                .await
            {
                Ok(true) => break,
                Ok(false) => continue,
                Err(error) => {
                    if let Ok(renewal) = renewals.try_recv() {
                        let _ = renewal.reply.send(Err(error));
                    } else {
                        eprintln!("native migration: {error}");
                    }
                }
            }
            if self.wait_to_retry().await {
                return;
            }
        }
        if progress.switched {
            let active = self.completed_runtime();
            self.finish_source_exit(&active.resources, progress).await;
        }
    }

    async fn finish_source_exit(
        &self,
        resources: &ResourceEndpoint,
        mut progress: NativeMigrationProgress,
    ) {
        let source = self.source().expect("migration source");
        let mut last = None;
        while !self.cancel.is_cancelled() {
            let result = async {
                let mut node = source.lock().await;
                commit_migration_departure(&mut node, None).await?;
                update_exit_progress(&node, &mut progress)
            }
            .await;
            if let Err(error) = result {
                eprintln!("native migration source departure: {error}");
                if self.wait_to_retry().await {
                    return;
                }
                continue;
            }
            self.publish(progress.clone());
            match progress.source_exit {
                SourceExit::GenesisConfirmationRequired => {
                    tokio::select! {
                        _ = self.cancel.cancelled() => return,
                        _ = self.exit_wake.notified() => {},
                    }
                }
                SourceExit::PendingDelivery { .. } => {
                    let _ = deliver_migration_departure(&source, resources, &mut last).await;
                    if self.wait_to_retry().await {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    async fn wait_to_retry(&self) -> bool {
        tokio::select! {
            _ = self.cancel.cancelled() => true,
            _ = self.renew_wake.notified() => false,
            _ = tokio::time::sleep(RETRY) => false,
        }
    }
}

impl NativeClient {
    #[cfg(feature = "replica-test-hooks")]
    pub(crate) fn migration_checkpoint(
        &self,
        observer: fn(crate::management_store::RecordCheckpoint),
    ) {
        *self
            .migration
            .target_checkpoint
            .lock()
            .expect("migration checkpoint") = Some(observer);
    }

    /// Confirm this device's migration to a trusted new-network invitation.
    /// While a precode redemption is still pending, a different precode for
    /// this same network explicitly renews contact without replacing the target.
    /// Automatic retries reuse the saved code and never start a fresh admission.
    pub async fn begin_network_migration(
        &self,
        invitation: &ClientInvitation,
    ) -> Result<NativeMigrationProgress, ClientError> {
        let _transition = self.migration.transition.lock().await;
        let runtime = self.runtime();
        runtime.require_ready()?;
        let source = runtime.node.lock().await;
        let progress = progress_for(&source, invitation)?;
        let previous = self.migration.progress();
        if source.admission_stage() != AdmissionStage::Complete
            || !source
                .status()
                .members
                .iter()
                .any(|(id, _)| *id == source.status().node_id)
        {
            return Err("this device cannot start a new migration".into());
        }
        crate::client_contact::import_contact(
            source.resource_configuration()?,
            invitation.bootstrap(),
        )?;
        let directory = source.directory.clone();
        drop(source);
        if let Some(previous) = &previous
            && !previous.preparation_ended()
        {
            if previous.switched
                || previous.destination != progress.destination
                || !matches!(
                    previous.phase,
                    MigrationPhase::Preparing | MigrationPhase::PendingMaterials
                )
                || invitation.code()?.is_none()
            {
                return Err("this device cannot start a new migration".into());
            }
            let (reply, result) = oneshot::channel();
            let sender = self
                .migration
                .renew
                .read()
                .expect("migration renewal")
                .clone()
                .ok_or("migration worker unavailable")?;
            sender
                .try_send(Renewal {
                    invitation: invitation.clone(),
                    reply,
                })
                .map_err(|_| "migration worker is busy or stopped")?;
            self.migration.renew_wake.notify_one();
            drop(_transition);
            return result.await?;
        }
        if previous.is_some() {
            // Rejected progress can be published just before its worker closes
            // the target. Join it before resetting that store or installing a successor.
            if let Some(worker) = self.migration.worker.lock().await.take() {
                worker.await?;
            }
            restart_client_invitation(&directory, invitation)?;
        } else {
            confirm_client_invitation(&directory, invitation)?;
        }
        self.start_migration_worker(invitation.clone(), progress.clone())
            .await;
        Ok(progress)
    }

    pub fn migration_progress(&self) -> Option<NativeMigrationProgress> {
        self.migration.progress()
    }

    /// Confirm the exact old-network self-departure using its retained genesis
    /// credential or an explicitly supplied card. This never changes the active network.
    pub async fn confirm_migration_source_exit(
        &self,
        card: Option<&RecoveryCard>,
    ) -> Result<NativeMigrationProgress, ClientError> {
        let _transition = self.migration.transition.lock().await;
        let mut progress = self
            .migration
            .progress()
            .filter(|progress| progress.switched)
            .ok_or("no switched migration")?;
        let source_handle = self
            .migration
            .source()
            .ok_or("migration source already closed")?;
        let mut source = source_handle.lock().await;
        if !matches!(
            migration_departure(&source)?,
            SourceExit::GenesisConfirmationRequired
        ) {
            return Err("old network does not require genesis confirmation".into());
        }
        let key = if let Some(card) = card {
            if card.anchor() != source.anchor {
                return Err("card belongs to another network".into());
            }
            SigningKey::from_bytes(card.seed())
        } else {
            source.saved_genesis_credential()?.root
        };
        commit_migration_departure(&mut source, Some(&key)).await?;
        update_exit_progress(&source, &mut progress)?;
        self.migration.publish(progress.clone());
        self.migration.exit_wake.notify_one();
        Ok(progress)
    }

    async fn start_migration_worker(
        &self,
        invitation: ClientInvitation,
        progress: NativeMigrationProgress,
    ) {
        let runtime = self.runtime();
        self.migration.install_source(runtime.node.clone());
        self.migration.publish(progress.clone());
        let driver = self.migration.clone();
        let (sender, renewals) = mpsc::channel(1);
        *driver.renew.write().expect("migration renewal") = Some(sender);
        *self.migration.worker.lock().await = Some(tokio::spawn(driver.run(
            self.host.clone(),
            invitation,
            renewals,
            progress,
        )));
    }
}

fn progress_for(
    source: &NativeNetwork,
    invitation: &ClientInvitation,
) -> Result<NativeMigrationProgress, ClientError> {
    let destination = invitation.material()?.anchor;
    if source.anchor == destination
        || source.status().node_id.as_bytes() == invitation.address.id.as_bytes()
    {
        return Err("migration requires another network and an independent contact".into());
    }
    Ok(NativeMigrationProgress {
        source: source.anchor,
        destination,
        phase: MigrationPhase::Preparing,
        admission: None,
        switched: false,
        source_exit: SourceExit::NotStarted,
    })
}

fn check_activation(directory: &Path) -> Result<(), ClientError> {
    if crate::native_node_replacement::replacement_paused(directory)? {
        return Err(crate::native_network::NodeError::ReplacementPaused.into());
    }
    Ok(())
}

async fn open_target(
    source: &NativeNetwork,
    invitation: &ClientInvitation,
    committed: Option<PathBuf>,
) -> Result<NativeNetwork, ClientError> {
    let switched = committed.is_some();
    let path = committed.unwrap_or_else(|| target_directory(&source.directory));
    let material = invitation.material()?;
    if !switched {
        check_activation(&path)?;
    }
    let mut node = if switched || path.try_exists()? {
        NativeNetwork::open_migration_context(&path).await?
    } else {
        NativeNetwork::join_migration(&path, material, &source.node_key).await?
    };
    if node.anchor != material.anchor || node.status().node_id != source.status().node_id {
        return Err("saved migration destination does not match the confirmed operation".into());
    }
    if !switched {
        if !path.join("resources.json").exists() {
            let configuration = crate::client_contact::import_contact(
                source.resource_configuration()?,
                invitation.bootstrap(),
            )?;
            node.save_resource_configuration(&configuration)?;
        }
        if invitation.code()?.is_some() && node.admission_stage() != AdmissionStage::Complete {
            select_target_code(source, &mut node, invitation).await?;
        } else if crate::client_contact::load_invitation(&node)?.is_none() {
            crate::client_contact::save_invitation(&node, invitation)?;
        }
        node.gate.restrict_lifecycle(Some(BTreeSet::from([
            ADMISSION_REQUEST_ALPN.to_vec(),
            PRECODE_REQUEST_ALPN.to_vec(),
            MEMBER_ALPN.to_vec(),
        ])));
    }
    Ok(node)
}

async fn select_target_code(
    source: &NativeNetwork,
    target: &mut NativeNetwork,
    invitation: &ClientInvitation,
) -> Result<(), ClientError> {
    let code = invitation.code()?.ok_or("missing migration precode")?;
    let seed = target.join.ok_or("missing migration binding")?.request_id;
    let selected = MigrationRedemption::binding(seed, invitation)?;
    if crate::client_contact::load_invitation(target)?
        .is_none_or(|old| !selected.is_current(seed, &old))
    {
        let config = crate::client_contact::import_contact(
            source.resource_configuration()?,
            invitation.bootstrap(),
        )?;
        target.store.clear_admission_history().await?;
        NativeClientRuntime::select_precode(target, &code, invitation, Some(&config)).await?;
    }
    target
        .store
        .save_local_admission_progress(selected.request, ApplicationProgress::Created)
        .await?;
    Ok(())
}

async fn update_target_progress(
    target: &NativeNetwork,
    progress: &mut NativeMigrationProgress,
) -> Result<(), ClientError> {
    progress.admission = NativeClientRuntime::read_admission_attempt(target).await?;
    let source = target.directory.parent().expect("managed migration target");
    progress.phase = match target.admission_stage() {
        AdmissionStage::Complete if target_validated(source)? => MigrationPhase::Validated,
        AdmissionStage::Complete => MigrationPhase::MaterialsSaved,
        AdmissionStage::PendingMaterials => MigrationPhase::PendingMaterials,
        _ => MigrationPhase::Preparing,
    };
    Ok(())
}

fn update_exit_progress(
    source: &NativeNetwork,
    progress: &mut NativeMigrationProgress,
) -> Result<(), ClientError> {
    progress.switched = true;
    progress.source_exit = migration_departure(source)?;
    progress.phase = progress.source_exit.phase_after_switch();
    Ok(())
}

fn restrict_source(source: &NativeNetwork) {
    source
        .gate
        .register_protocol(DEPARTURE_ALPN, ProtocolScope::AdmissionRequest);
    source
        .gate
        .restrict_lifecycle(Some(BTreeSet::from([DEPARTURE_ALPN.to_vec()])));
}

impl MigrationDriver {
    async fn receive_target(
        &self,
        resources: &ResourceEndpoint,
        target: &mut NativeNetwork,
        invitation: &ClientInvitation,
    ) -> Result<(), ClientError> {
        let code = invitation.code()?;
        let alpn = if code.is_some() {
            PRECODE_REQUEST_ALPN
        } else {
            ADMISSION_REQUEST_ALPN
        };
        let (delivery, attempt) = tokio::select! {
            _ = self.cancel.cancelled() => return Ok(()),
            _ = self.renew_wake.notified() => return Ok(()),
            result = resources.connect_migration(invitation.address.clone(), alpn, &target.gate, true) => result?,
        };
        let connection = delivery
            .control()
            .map_err(|error| attempt.failed(error.to_string()))?;
        #[cfg(feature = "replica-test-hooks")]
        if let Some(observer) = *self.target_checkpoint.lock().expect("migration checkpoint") {
            target.store.set_checkpoint_observer(observer);
        }
        let result = async {
            let exchange = if let Some(code) = &code {
                // Only this worker can publish a renewal or commit a reply.
                let seed = target.join.ok_or("missing migration binding")?.request_id;
                let selected = MigrationRedemption::binding(seed, invitation)?;
                let saved = crate::client_contact::load_invitation(target)?
                    .ok_or("missing migration invitation")?;
                if !selected.is_current(seed, &saved) {
                    return Err("migration contact superseded".into());
                }
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return Ok(()),
                    _ = self.renew_wake.notified() => return Ok(()),
                    response = target.request_precode_admission(&connection, code) => response?,
                }
            } else {
                target.request_manual_admission(&connection).await?
            };
            if let ManualExchange::Materials(delivery) = exchange {
                target.complete_manual_admission(delivery).await?;
            }
            Ok::<(), ClientError>(())
        }
        .await;
        connection.close(0u32.into(), b"migration admission ended");
        match result {
            Ok(()) => {
                attempt.succeeded();
                Ok(())
            }
            Err(error) => Err(attempt.failed(error.to_string()).into()),
        }
    }
}

fn validation_peer(
    target: &NativeNetwork,
    invitation: &ClientInvitation,
    last: &mut Option<EndpointId>,
) -> Option<EndpointAddr> {
    let status = target.status();
    let peers = status.members.iter().filter_map(|(id, _)| {
        (*id != status.node_id)
            .then(|| EndpointId::from_bytes(id.as_bytes()).ok())
            .flatten()
    });
    let peer = crate::service_protocol::next_member_sync_peer(peers, *last)?;
    *last = Some(peer);
    if peer == invitation.address.id {
        Some(invitation.address.clone())
    } else {
        Some(EndpointAddr::new(peer))
    }
}

async fn validate_member(
    resources: &ResourceEndpoint,
    target: &NativeNetwork,
    address: EndpointAddr,
    cancel: &CancellationToken,
) -> Result<(), ClientError> {
    let deadline = resources.contact_deadline();
    let (delivery, attempt) = tokio::select! {
        _ = cancel.cancelled() => return Err("migration closed".into()),
        result = resources.connect_migration(address, MEMBER_ALPN, &target.gate, false) => result?,
    };
    let connection = delivery
        .business()
        .map_err(|error| attempt.failed(error.to_string()))?;
    let result = tokio::time::timeout_at(deadline.into(), async {
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(b"PING").await?;
        send.finish()?;
        if recv.read_to_end(64).await? != b"PONG"
            || !target.gate.allows(&connection, ProtocolScope::Member)
        {
            return Err("target member did not complete the validated data exchange".into());
        }
        Ok::<(), ClientError>(())
    })
    .await;
    connection.close(0u32.into(), b"migration validation ended");
    match result {
        Ok(Ok(())) => {
            attempt.succeeded();
            Ok(())
        }
        Ok(Err(error)) => Err(attempt.failed(error.to_string()).into()),
        Err(error) => Err(attempt.failed(error.to_string()).into()),
    }
}

enum SwitchFailure {
    RestoreSource(ClientError),
    UnknownCommit(ClientError),
}

fn classify_switch_commit(
    publication: Result<(), crate::native_network::NodeError>,
    committed: impl FnOnce() -> Result<bool, crate::native_network::NodeError>,
) -> Result<(), SwitchFailure> {
    match publication {
        Ok(()) => Ok(()),
        Err(error) => match committed() {
            Ok(true) => Ok(()),
            Ok(false) => Err(SwitchFailure::RestoreSource(error.into())),
            Err(commit_error) => Err(SwitchFailure::UnknownCommit(
                format!(
                    "migration switch failed ({error}) and commit state could not be verified ({commit_error})"
                )
                .into(),
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_management::ManagementAction;

    #[tokio::test]
    async fn switch_reads_current_relay_choice_and_guest_notes_follow_the_issuer() {
        use crate::{
            local_api::host_features,
            native_pairing::test_delivery::issuer,
            service_policy::{Service, ServiceRule},
        };
        use miocube_types::host_ipc::{UserControlRequest, UserControlResponse};

        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("source");
        let mover = Arc::new(issuer(&profile).await.unwrap());
        let destination = issuer(&directory.path().join("destination")).await.unwrap();
        let invitation = destination.invitation().await.unwrap();
        mover.begin_network_migration(&invitation).await.unwrap();
        let request = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some((request, _)) = destination
                    .requests_with_display_names()
                    .await
                    .unwrap()
                    .pop()
                {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert!(mover.member_links().await.member_data_relay_enabled);
        mover.set_member_data_relay_enabled(false).await.unwrap();
        destination.approve(&request).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !mover
                .migration_progress()
                .is_some_and(|progress| progress.switched)
            {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert!(!mover.member_links().await.member_data_relay_enabled);
        let target = target_directory(&profile);
        assert_eq!(
            crate::network_migration::migration_target_for_identity_purge(&profile).unwrap(),
            Some(target.clone())
        );

        mover
            .set_service_rule(
                mover.status().await.node.node_id,
                Service::Files,
                None,
                ServiceRule {
                    guests: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let UserControlResponse::GuestInvitationCreated { guest_id, .. } = host_features::call(
            mover.clone(),
            &profile,
            UserControlRequest::CreateGuestInvitation {
                alias: Some("Visiting laptop".into()),
                services: vec!["files".into()],
                ttl_secs: 300,
            },
        )
        .await
        .unwrap() else {
            panic!("expected a guest invitation");
        };
        let name = format!("guest-alias-{guest_id}.txt");
        assert!(!profile.join(&name).exists());
        assert_eq!(
            std::fs::read_to_string(target.join(name)).unwrap(),
            "Visiting laptop"
        );
        Arc::into_inner(mover).unwrap().close().await.unwrap();

        let reopened = NativeClient::open(&profile, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(!reopened.member_links().await.member_data_relay_enabled);
        let guests = host_features::read_host_features(&reopened, false, false)
            .await
            .guests
            .unwrap();
        assert_eq!(guests.len(), 1);
        assert_eq!(guests[0].alias.as_deref(), Some("Visiting laptop"));
        reopened.set_member_data_relay_enabled(true).await.unwrap();
        assert!(reopened.member_links().await.member_data_relay_enabled);
        reopened.close().await.unwrap();
        destination.close().await.unwrap();
    }

    #[tokio::test]
    async fn reopening_after_renewal_rebinds_the_original_target_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let source = NativeNetwork::create(directory.path().join("source"))
            .await
            .unwrap();
        let mut issuer = NativeNetwork::create(directory.path().join("issuer"))
            .await
            .unwrap();
        let mut issue = async || {
            let code = issuer
                .issue_precode(crate::service_policy::now() + 600, Some(1))
                .await
                .unwrap();
            ClientInvitation::new(
                code.invitation().encode(),
                EndpointAddr::new(code.invitation().contact),
                Some(code.encode()),
                Default::default(),
            )
            .unwrap()
        };
        let old = issue().await;
        let new = issue().await;
        confirm_client_invitation(&source.directory, &old).unwrap();
        let target = open_target(&source, &old, None).await.unwrap();
        let seed = target.join.unwrap().request_id;
        let first = MigrationRedemption::binding(seed, &old).unwrap();
        let next = MigrationRedemption::renew(
            MigrationPhase::Preparing,
            seed,
            EndpointId::from_bytes(source.status().node_id.as_bytes()).unwrap(),
            &old,
            &new,
            NativeClientRuntime::read_admission_attempt(&target)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_ne!(first, next);
        target.close().await;
        // A crash between publishing the intent and updating target files
        // must never trigger the manual rejection/recreation path.
        crate::network_migration::renew_client_invitation(&source.directory, &new).unwrap();
        let saved = client_invitation(&source.directory).unwrap().unwrap();
        let target = open_target(&source, &saved, None).await.unwrap();
        assert_eq!(seed, target.join.unwrap().request_id);
        assert_eq!(target.status().node_id, source.status().node_id);
        assert!(!first.is_current(seed, &saved));
        let attempt = NativeClientRuntime::read_admission_attempt(&target)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attempt.request_id, next.request);
        assert_eq!(attempt.progress, ApplicationProgress::Created);
        assert_eq!(source.admission_stage(), AdmissionStage::Complete);
        target.close().await;
        source.close().await;
        issuer.close().await;
    }

    #[tokio::test]
    async fn ended_membership_reports_source_exited_without_a_delivery_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let mut source = NativeNetwork::create(directory.path().join("source"))
            .await
            .unwrap();
        let destination = NativeNetwork::create(directory.path().join("destination"))
            .await
            .unwrap();
        let mut progress = NativeMigrationProgress {
            source: source.anchor,
            destination: destination.anchor,
            phase: MigrationPhase::Switched,
            switched: true,
            admission: None,
            source_exit: SourceExit::NotStarted,
        };
        update_exit_progress(&source, &mut progress).unwrap();
        assert_eq!(progress.phase, MigrationPhase::Switched);
        assert_eq!(
            progress.source_exit,
            SourceExit::GenesisConfirmationRequired
        );
        assert_eq!(
            progress.public_json()["replacement_readiness"],
            "ConfirmSourceExit"
        );
        let local = source.status().node_id;
        let mut session = source.begin_management_session();
        source
            .confirm_genesis_action(
                &mut session,
                source.saved_genesis_credential().unwrap(),
                ManagementAction::RemoveMember(local),
                Duration::from_secs(30),
            )
            .unwrap();
        source
            .manage(&mut session, ManagementAction::RemoveMember(local))
            .await
            .unwrap();
        update_exit_progress(&source, &mut progress).unwrap();
        let view = progress.public_json();
        assert_eq!(view["phase"], "SourceExited");
        assert_eq!(view["replacement_readiness"], "Ready");
        assert_eq!(
            view["source_exit"],
            serde_json::json!({"stage":"MembershipAlreadyEnded"})
        );
        destination.close().await;
        source.close().await;
    }

    #[test]
    fn classify_switch_commit_distinguishes_committed_uncommitted_and_unknown() {
        use crate::native_network::NodeError;

        assert!(classify_switch_commit(Ok(()), || unreachable!("already succeeded")).is_ok());
        assert!(
            classify_switch_commit(Err(NodeError::InvalidData), || Ok(true)).is_ok(),
            "committed target switch must proceed instead of rolling back"
        );
        assert!(matches!(
            classify_switch_commit(Err(NodeError::InvalidData), || Ok(false)),
            Err(SwitchFailure::RestoreSource(_))
        ));
        assert!(matches!(
            classify_switch_commit(Err(NodeError::InvalidData), || Err(NodeError::InvalidData),),
            Err(SwitchFailure::UnknownCommit(_))
        ));
    }

    #[tokio::test]
    async fn stop_closes_independent_source_sqlite_pool_and_keeps_active_when_same() {
        use crate::resources::{LanDiscovery, ResourceConfig, ResourceUse};

        let mut offline_config = ResourceConfig::default();
        offline_config.replacement = Some(vec![]);
        offline_config.lan_discovery = LanDiscovery::Disabled;
        offline_config.disabled_uses = BTreeSet::from([
            ResourceUse::Observation,
            ResourceUse::Lookup,
            ResourceUse::Signaling,
            ResourceUse::DataRelay,
        ]);

        let dir = tempfile::tempdir().unwrap();

        // Case 1: switched migration where source is distinct from active node.
        let active = NativeNetwork::create(dir.path().join("active"))
            .await
            .unwrap();
        active.save_resource_configuration(&offline_config).unwrap();
        let source = NativeNetwork::create(dir.path().join("source"))
            .await
            .unwrap();
        let source_pool = source.store.pool.clone();
        let client = NativeClient::start(active, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let active_pool = client.runtime().node.lock().await.store.pool.clone();
        client
            .migration
            .install_source(Arc::new(Mutex::new(source)));

        client.migration.stop().await.unwrap();
        assert!(
            source_pool.is_closed(),
            "independent migration source SQLite pool must close during stop()"
        );
        assert!(
            !active_pool.is_closed(),
            "active runtime SQLite pool must stay open until client close"
        );
        client.close().await.unwrap();
        assert!(active_pool.is_closed());

        // Case 2: pre-switch migration where source points to the same node as active.
        let shared = NativeNetwork::create(dir.path().join("shared"))
            .await
            .unwrap();
        shared.save_resource_configuration(&offline_config).unwrap();
        let client = NativeClient::start(shared, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let shared_node = client.runtime().node.clone();
        let shared_pool = shared_node.lock().await.store.pool.clone();
        client.migration.install_source(shared_node);

        client.migration.stop().await.unwrap();
        assert!(
            !shared_pool.is_closed(),
            "shared active/source pool must not close prematurely in stop()"
        );
        assert!(
            client.migration.source().is_none(),
            "stop() must release its extra source handle so runtime teardown can unwrap"
        );
        client.close().await.unwrap();
        assert!(shared_pool.is_closed());
    }
}

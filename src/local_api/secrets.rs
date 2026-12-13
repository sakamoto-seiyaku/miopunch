use zeroize::Zeroizing;

use crate::{
    native_node_replacement::{PauseRejected, portable_settings, read_or_default},
    node_backup::{NodeBackup, PortableNode, ReplacementPackage, ReplacementReceipt, RestoredNode},
    recovery_card::{PlaintextPaperConfirmation, RecoveryCard},
};

use super::*;

// Argon2 deliberately consumes substantial memory. A connection limit alone
// is not an adequate bound on concurrent recovery/backup operations.
use crate::native_client::SECRET_WORKER;

fn reserve_worker() -> ApiResult<tokio::sync::SemaphorePermit<'static>> {
    SECRET_WORKER.try_acquire().map_err(|_| {
        error(
            Code::Busy,
            "another backup or recovery operation is in progress",
        )
    })
}

const RECOVERY_CARD_INPUT_LIMIT: usize = 16 * 1024;

fn check_card_size(bytes: usize) -> ApiResult<()> {
    if bytes > RECOVERY_CARD_INPUT_LIMIT {
        return Err(invalid("recovery card input is too large"));
    }
    Ok(())
}

/// Verify caller-owned text offline. Only the public identity leaves the worker.
/// A missing passphrase explicitly selects a paper card, never a fallback.
pub async fn verify_recovery_card(
    text: LocalApiSecret,
    passphrase: Option<RecoveryPassphrase>,
) -> ApiResult<NetworkId> {
    check_card_size(text.len())?;
    let worker = passphrase.as_ref().map(|_| reserve_worker()).transpose()?;
    tokio::task::spawn_blocking(move || {
        let _worker = worker;
        let card = match passphrase {
            Some(passphrase) => RecoveryCard::import_encrypted(&text, &passphrase),
            None => RecoveryCard::import_paper(&text, PlaintextPaperConfirmation::Confirmed),
        }
        .map_err(|_| invalid("invalid recovery card or passphrase"))?;
        Ok(network_id(card.anchor()))
    })
    .await
    .map_err(|_| error(Code::Internal, "recovery card verification worker stopped"))?
}

/// Read only an explicitly selected file. Pasted input is never a path.
pub async fn read_recovery_card_file(path: PathBuf) -> ApiResult<LocalApiSecret> {
    tokio::task::spawn_blocking(move || {
        use io::Read as _;
        let unavailable = || invalid("could not read the selected recovery card");
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt as _;
            // Opening a FIFO must not block the reader before the handle check.
            options.custom_flags((OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32);
        }
        #[cfg(windows)]
        if !fs::metadata(&path).map_err(|_| unavailable())?.is_file() {
            return Err(unavailable());
        }
        let file = options.open(path).map_err(|_| unavailable())?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};

            // SAFETY: the file owns the live handle for this call.
            if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
                return Err(unavailable());
            }
        }
        if !file.metadata().map_err(|_| unavailable())?.is_file() {
            return Err(unavailable());
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(RECOVERY_CARD_INPUT_LIMIT + 1));
        file.take((RECOVERY_CARD_INPUT_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable())?;
        check_card_size(bytes.len())?;
        let text =
            std::str::from_utf8(&bytes).map_err(|_| invalid("invalid recovery card text"))?;
        Ok(text.to_owned().into())
    })
    .await
    .map_err(|_| error(Code::Internal, "recovery card reader stopped"))?
}

pub(super) async fn export_card(
    client: &NativeClient,
    passphrase: Option<RecoveryPassphrase>,
) -> ApiResult {
    let worker = passphrase.as_ref().map(|_| reserve_worker()).transpose()?;
    let (card, origin) = client.prepare_recovery_export().await.map_err(|_| {
        error(
            Code::NotFound,
            "this node does not hold a recovery credential",
        )
    })?;
    let card_text = tokio::task::spawn_blocking(move || -> io::Result<LocalApiSecret> {
        let _worker = worker;
        Ok(match passphrase {
            Some(passphrase) => card.export_encrypted(&passphrase)?.into(),
            None => {
                let mut text = card.export_paper(PlaintextPaperConfirmation::Confirmed);
                std::mem::take(&mut *text).into()
            }
        })
    })
    .await
    .map_err(|_| error(Code::Internal, "recovery card export worker stopped"))?
    .map_err(|_| invalid("invalid recovery card passphrase"))?;
    // Delivery over IPC is not proof of durable save on the caller's side.
    Ok(Response::RecoveryCard { card_text, origin })
}

pub(super) async fn record_recovery_delivery(
    client: &NativeClient,
    origin: RecoveryExportOrigin,
) -> ApiResult {
    client
        .record_recovery_file_delivery(origin)
        .await
        .map_err(LocalApiError::recovery_save)?;
    Ok(Response::Ok)
}

pub(super) async fn acknowledge_recovery_saved(client: &NativeClient) -> ApiResult {
    client
        .acknowledge_recovery_saved()
        .await
        .map_err(LocalApiError::recovery_save)?;
    Ok(Response::Ok)
}

/// Produce only encrypted bytes; paths belong to the receiving process.
pub async fn prepare_host_backup(
    client: &NativeClient,
    passphrase: RecoveryPassphrase,
) -> ApiResult<LocalApiSecret> {
    validate_passphrase(&passphrase)?;
    let worker = reserve_worker()?;
    let handle = tokio::runtime::Handle::current();
    let runtime = client.runtime();
    tokio::task::spawn_blocking(move || {
        let _worker = worker;
        let backup = handle
            .block_on(async {
                let node = runtime.node.lock().await;
                let services = runtime.services.lock().await;
                let bundle = services.snapshot(&node).await?;
                let auth = services.access_shared(&node)?.auth.clone();
                let local = node.status().node_id;
                let (admission, native_rotation) =
                    crate::native_control_backup::export(&node).await?;
                let recoveries = node.store.export_recovery_evidence().await?;
                let recovery = node.recovery.map(|binding| {
                    let proof = recoveries
                        .iter()
                        .find(|proof| proof.target == local && proof.attempt == binding.attempt);
                    crate::management_recovery_wire::RecoveryIntent {
                        contact: binding.contact,
                        attempt: binding.attempt,
                        authorization: proof.and_then(|proof| proof.authorization),
                        complete: proof.is_some_and(|proof| proof.phase == 3),
                    }
                });
                let recovery_save: serde_json::Value =
                    read_or_default(&node.directory.join("client.recovery-save"))?;
                Ok::<_, ClientError>(NodeBackup {
                    package: ReplacementPackage::new(local, node.anchor),
                    node: PortableNode {
                        key: *node.node_key.as_bytes(),
                        network: node.anchor,
                        history: crate::device_operation::PortableHistory {
                            records: bundle.management,
                            operations: crate::native_device_management::load(&node)?,
                        },
                        pending_records: node.store.unapplied_records().await?,
                        authorization: auth.authorization_origin_at(local, &auth.tips(), false),
                        generation: node.scope.secret_generation(),
                        secret: node.secret.as_ref().map(|secret| *secret.saved_bytes()),
                        device_naming: node.device_naming.clone(),
                        genesis_seed: if node.directory.join("genesis.credential").exists() {
                            Some(*node.saved_genesis_credential()?.root.as_bytes())
                        } else {
                            None
                        },
                        recovery_exported: recovery_save["exported"] == true,
                        recovery_saved: recovery_save["saved"] == true,
                        complete_invitation: crate::client_contact::load_invitation(&node)?,
                        services: bundle.services,
                        guest: services.guest.clone(),
                        custody: read_or_default(&node.directory.join("credential.custody"))?,
                        recovery,
                        recoveries,
                        admission,
                        native_rotation,
                        settings: portable_settings(&node)?,
                    },
                })
            })
            .map_err(failed("could not snapshot portable node state"))?;
        backup
            .export_encrypted(&passphrase)
            .map(Into::into)
            .map_err(|_| error(Code::Internal, "could not encrypt the portable node backup"))
    })
    .await
    .map_err(|_| error(Code::Internal, "backup export worker stopped"))?
}

/// Verify the Session 0 envelope and save it from the interactive companion.
pub async fn save_host_backup(
    path: PathBuf,
    envelope: LocalApiSecret,
    passphrase: RecoveryPassphrase,
) -> ApiResult<()> {
    let worker = reserve_worker()?;
    tokio::task::spawn_blocking(move || {
        let _worker = worker;
        NodeBackup::import_encrypted(&envelope, &passphrase)
            .map_err(|_| invalid("invalid encrypted backup returned by the host"))?;
        write_backup(&path, &envelope)
    })
    .await
    .map_err(|_| error(Code::Internal, "backup writer stopped"))?
}

fn write_backup(path: &Path, envelope: &LocalApiSecret) -> ApiResult<()> {
    crate::native_files::write_private_new_atomic(path, envelope.as_bytes())
        .map_err(|_| error(Code::Internal, "could not save the encrypted backup"))
}

pub async fn export_host_backup(
    client: &NativeClient,
    path: PathBuf,
    passphrase: RecoveryPassphrase,
) -> ApiResult<()> {
    let envelope = prepare_host_backup(client, passphrase).await?;
    tokio::task::spawn_blocking(move || write_backup(&path, &envelope))
        .await
        .map_err(|_| error(Code::Internal, "backup writer stopped"))?
}

impl LocalApiServer {
    pub(super) fn check_archive_support(&self, operation: ArchiveOperation) -> ApiResult<()> {
        if (self.host_mode == LocalApiHostMode::WindowsService || self.host_hooks.is_some())
            && !matches!(operation, ArchiveOperation::BackupExport)
        {
            return Err(error(
                Code::Unsupported,
                "the host does not support importing or replacing its node through LocalAPI",
            ));
        }
        Ok(())
    }

    pub(super) async fn serve_archive<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        request_id: u64,
        operation: ArchiveOperation,
        passphrase: RecoveryPassphrase,
    ) -> Result<(), IpcError> {
        // Hold one slot through the last byte, not just during Argon2. Never
        // hold the lifecycle lock while waiting for an upload or download.
        let lease = ConnectionLeaseGuard::allocate(self.leases.clone());
        let open = || {
            self.check_archive_support(operation)?;
            validate_passphrase(&passphrase)?;
            if let ArchiveOperation::Import { length } = operation
                && !archive::valid_length(length)
            {
                return Err(invalid("invalid node archive length"));
            }
            lease
                .acquire_stream()
                .map_err(|err| error(Code::Busy, err.description()))?;
            self.archive.begin()
        };
        let _slot = match open() {
            Ok(slot) => slot,
            Err(err) => return respond(stream, request_id, err.into()).await,
        };

        if let ArchiveOperation::Import { length } = operation {
            respond(stream, request_id, Response::ArchiveReady { length }).await?;
            let envelope = archive::receive(stream, length).await?;
            let server = self.clone();
            let result = self
                .archive_transition(async move { server.import_backup(envelope, passphrase).await })
                .await;
            return respond(stream, request_id, result.unwrap_or_else(Response::from)).await;
        }

        let result = match operation {
            ArchiveOperation::BackupExport => match self.active().await {
                Ok(active) => prepare_host_backup(&active.client, passphrase).await,
                Err(err) => Err(err),
            },
            ArchiveOperation::ReplacementExport => {
                let server = self.clone();
                self.archive_transition(async move { server.export_replacement(passphrase).await })
                    .await
            }
            ArchiveOperation::Import { .. } => unreachable!(),
        };
        let envelope = match result {
            Ok(envelope) => envelope,
            Err(err) => return respond(stream, request_id, err.into()).await,
        };
        let length = envelope.len() as u64;
        if !archive::valid_length(length) {
            return respond(
                stream,
                request_id,
                invalid("invalid node archive length").into(),
            )
            .await;
        }
        respond(stream, request_id, Response::ArchiveReady { length }).await?;
        archive::send(stream, envelope.as_bytes()).await
    }

    // Once started, disk mutations must finish even if the connection goes away.
    async fn archive_transition<T: Send + 'static>(
        &self,
        work: impl Future<Output = ApiResult<T>> + Send + 'static,
    ) -> ApiResult<T> {
        let transition = self.transition.clone();
        let task = self.lifecycle.spawn(async move {
            let _transition = transition.begin()?;
            work.await
        })?;
        task.await
            .map_err(|_| error(Code::Internal, "archive worker stopped"))?
    }

    async fn import_backup(
        &self,
        envelope: LocalApiSecret,
        passphrase: RecoveryPassphrase,
    ) -> ApiResult {
        // Native replacement owns SECRET_WORKER. Never reserve it recursively.
        let target = {
            let mut state = self.state.write().await;
            if !matches!(state.node, Node::Unconfigured) {
                return Err(error(
                    Code::Conflict,
                    "backup import requires an empty node directory",
                ));
            }
            let dir = self.fresh_node_dir()?;
            state.node = Node::Starting;
            dir
        };
        let handle = tokio::runtime::Handle::current();
        let imported = tokio::task::spawn_blocking(move || {
            handle
                .block_on(NativeClient::restore_node_replacement(
                    &envelope,
                    target,
                    BIND,
                    &passphrase,
                ))
                .map_err(|_| invalid("could not restore the encrypted backup with that passphrase"))
        })
        .await
        .unwrap_or_else(|_| Err(error(Code::Internal, "backup import worker stopped")));

        match imported {
            Ok(client) => {
                self.publish_client(client).await;
                Ok(Response::Ok)
            }
            Err(err) => {
                self.restore_idle().await?;
                Err(err)
            }
        }
    }

    /// The Admin grant is checked before dispatch. A paused or retired source
    /// must never be opened just to inspect it or finish a previous cleanup.
    pub(super) async fn replacement_action(&self, action: LocalApiAdminAction) -> ApiResult {
        self.check_archive_support(ArchiveOperation::ReplacementExport)?;
        let server = self.clone();
        let replacement = self
            .archive_transition(async move {
                use LocalApiAdminAction as Action;
                use LocalApiReplacementStatus as Status;

                if matches!(
                    action,
                    Action::AbortReplacement {
                        target_not_activated: false,
                        ..
                    }
                ) {
                    return Err(error(
                        Code::ConfirmationRequired,
                        "confirm that the replacement target was never activated",
                    ));
                }
                let identity = match &server.state.read().await.node {
                    Node::Unconfigured if matches!(action, Action::ReplacementStatus) => {
                        return Ok(Status::None);
                    }
                    Node::Running(active) if matches!(action, Action::ReplacementStatus) => {
                        let runtime = active.client.runtime();
                        let node = runtime.node.lock().await;
                        let restored = read_or_default(
                            &node
                                .directory
                                .join(crate::native_node_replacement::RESTORED),
                        )
                        .map_err(failed("could not read replacement state"))?;
                        return target_status(restored, node.status().node_id, node.anchor);
                    }
                    Node::Down(identity) => identity.clone(),
                    _ => return Err(error(Code::Conflict, "no paused replacement source")),
                };
                let profile = server.saved_node_dir()?;
                let status = tokio::task::spawn_blocking(move || {
                    stopped_replacement(&profile, identity, action)
                })
                .await
                .map_err(|_| error(Code::Internal, "replacement worker stopped"))??;
                if matches!(status, Status::SourceRetired { .. }) {
                    server.state.write().await.node = Node::Down(None);
                }
                Ok(status)
            })
            .await?;
        Ok(Response::AdminAction {
            result: LocalApiAdminResult::ReplacementStatus { replacement },
        })
    }

    async fn export_replacement(
        &self,
        passphrase: RecoveryPassphrase,
    ) -> ApiResult<LocalApiSecret> {
        // retry_node_replacement_backup acquires the shared permit itself.
        let dir = match self.active().await {
            Ok(active) => {
                let pause = active.client.pause_for_replacement().await.map_err(|err| {
                    let code = match err {
                        PauseRejected::Migration
                        | PauseRejected::Admissions(_)
                        | PauseRejected::Absent(_) => Code::Conflict,
                        PauseRejected::NotReady(_) | PauseRejected::Snapshot(_) => Code::Internal,
                    };
                    error(code, err.to_string())
                })?;
                self.take_running().await?;
                let identity = Identity::from(&active.client.status().await);
                // Release the migration lock before joining its worker. A host
                // can retain an Arc, so stop the runtime even on uncertain I/O.
                let source = pause.into_source();
                let retired = retire(&active.client).await;
                self.state.write().await.node = Node::Down(Some(identity));
                retired.map_err(failed("could not completely stop the replacement source"))?;
                source.map_err(|err| error(Code::Internal, err.to_string()))?
            }
            Err(_) if !matches!(self.state.read().await.node, Node::Down(_)) => {
                return Err(error(Code::NotRunning, "there is no replacement source"));
            }
            Err(_) => self.saved_node_dir()?, // Retry the paused export without reopening it.
        };

        let handle = tokio::runtime::Handle::current();
        let scratch_dir = self.data_dir.clone();
        tokio::task::spawn_blocking(move || {
            let scratch = Scratch::create(&scratch_dir)
                .map_err(|_| error(Code::Internal, "could not allocate replacement staging"))?;
            let archive = scratch.0.join("archive");
            handle
                .block_on(NativeClient::retry_node_replacement_backup(
                    &dir,
                    &archive,
                    &passphrase,
                ))
                .map_err(failed("could not export the paused replacement source"))?;
            let length = archive
                .metadata()
                .map_err(|_| error(Code::Internal, "could not inspect replacement staging"))?
                .len();
            if !archive::valid_length(length) {
                return Err(invalid("invalid node archive length"));
            }
            std::fs::read_to_string(&archive)
                .map(Into::into)
                .map_err(|_| {
                    error(
                        Code::Internal,
                        "could not read the encrypted replacement archive",
                    )
                })
        })
        .await
        .map_err(|_| error(Code::Internal, "replacement export worker stopped"))?
    }
}

fn target_status(
    state: Option<RestoredNode>,
    identity: p2panda_core::VerifyingKey,
    anchor: crate::management_auth::NetworkAnchor,
) -> ApiResult<LocalApiReplacementStatus> {
    use LocalApiReplacementStatus as Status;

    let Some(state) = state else {
        return Ok(Status::None);
    };
    let package_id = DigestId::from_bytes(*state.package.id.as_bytes());
    match state.qualified_receipt(identity, anchor) {
        Ok(receipt) => Ok(Status::TargetReady {
            package_id,
            receipt: serde_json::to_string(receipt)
                .map_err(|_| error(Code::Internal, "could not encode replacement receipt"))?
                .into(),
        }),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            Ok(Status::TargetQualifying { package_id })
        }
        Err(_) => Err(error(
            Code::Conflict,
            "invalid restored node identity or receipt",
        )),
    }
}

fn stopped_replacement(
    profile: &Path,
    identity: Option<Identity>,
    action: LocalApiAdminAction,
) -> ApiResult<LocalApiReplacementStatus> {
    use crate::{
        native_migration::{active_node_directory, marker_present},
        native_node_replacement::{RESTORED, RETIRED, SOURCE, replacement_paused},
    };
    use LocalApiAdminAction as Action;
    use LocalApiReplacementStatus as Status;

    let dir = active_node_directory(profile).map_err(failed("could not locate replacement"))?;
    let conflict = || {
        error(
            Code::Conflict,
            "replacement package or receipt does not match",
        )
    };
    if !replacement_paused(&dir).map_err(|_| conflict())? {
        if !matches!(action, Action::ReplacementStatus) {
            return Err(conflict());
        }
        let state: Option<RestoredNode> = read_or_default(&dir.join(RESTORED))
            .map_err(failed("could not read replacement state"))?;
        let Some(state) = state else {
            return Ok(Status::None);
        };
        let local = state.package.identity;
        let anchor = state.package.network;
        let expected = identity.ok_or_else(conflict)?;
        if local.as_bytes() != expected.node_id.as_bytes()
            || network_id(anchor) != expected.network_id
        {
            return Err(conflict());
        }
        return target_status(Some(state), local, anchor);
    }
    // replacement_paused verified this marker and either the persisted source
    // identity or its tombstone. Only the package is needed for the UI.
    #[derive(serde::Deserialize)]
    struct Pause {
        package: ReplacementPackage,
    }
    let pause: Pause = serde_json::from_slice(
        &fs::read(dir.join(SOURCE)).map_err(|_| error(Code::Internal, "could not read pause"))?,
    )
    .map_err(|_| conflict())?;
    let package_id = DigestId::from_bytes(*pause.package.id.as_bytes());
    let prior = marker_present(&dir.join(RETIRED)).map_err(failed("could not read retirement"))?;
    match action {
        Action::ReplacementStatus if prior => Ok(Status::SourceRetired { package_id }),
        Action::ReplacementStatus => Ok(Status::SourcePaused { package_id }),
        Action::FinalizeReplacement { receipt } => {
            let receipt: ReplacementReceipt = serde_json::from_str(receipt.as_str())
                .map_err(|_| invalid("invalid replacement receipt"))?;
            let saved =
                if prior {
                    Some(
                        serde_json::from_slice(&fs::read(dir.join(RETIRED)).map_err(|_| {
                            error(Code::Internal, "could not read retirement receipt")
                        })?)
                        .map_err(|_| conflict())?,
                    )
                } else {
                    None
                };
            receipt
                .retirement(&pause.package, saved.as_ref())
                .map_err(|_| conflict())?;
            NativeClient::finalize_node_replacement(profile, &receipt).map_err(failed(
                "replacement cleanup incomplete; retry with the same receipt",
            ))?;
            Ok(Status::SourceRetired { package_id })
        }
        Action::AbortReplacement {
            package_id: requested,
            target_not_activated: true,
        } if !prior && requested == package_id => {
            NativeClient::abort_node_replacement(profile, pause.package.id, true)
                .map_err(failed("could not abort the paused replacement"))?;
            Ok(Status::None)
        }
        _ => Err(conflict()),
    }
}

fn validate_passphrase(passphrase: &str) -> ApiResult<()> {
    crate::encrypted_envelope::validate_passphrase(passphrase)
        .map_err(|_| invalid("invalid backup passphrase"))
}

struct Scratch(PathBuf);

impl Scratch {
    fn create(parent: &Path) -> io::Result<Self> {
        let dir = parent.join(format!(".localapi-backup-{:032x}", rand::random::<u128>()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join("archive"));
        let _ = std::fs::remove_dir(&self.0);
    }
}

pub(super) async fn qualify_restored(active: Active) {
    let client = Arc::downgrade(&active.client);
    let cancel = active.cancel;
    loop {
        {
            let Some(client) = client.upgrade() else {
                break;
            };
            let status = client.status().await;
            if status.replacement_ready || status.membership_ended {
                break;
            }
            let peers = status
                .node
                .members
                .into_iter()
                .filter(|(peer, _)| *peer != status.node.node_id);
            for (peer, _) in peers {
                let Ok(peer) = iroh::EndpointId::from_bytes(peer.as_bytes()) else {
                    continue;
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    result = client.complete_node_replacement(iroh::EndpointAddr::new(peer)) => {
                        if result.is_ok() { return; }
                    }
                }
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {},
        }
    }
}

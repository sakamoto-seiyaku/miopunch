use zeroize::Zeroizing;

use crate::{
    native_node_replacement::{PauseRejected, portable_settings, read_or_default},
    node_backup::{NodeBackup, PortableNode, ReplacementPackage},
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
                let (_, contact) = runtime.resources.invitation_contact()?;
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
                        records: bundle.management,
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
                        operations: crate::native_device_management::load(&node)?,
                        custody: read_or_default(&node.directory.join("credential.custody"))?,
                        recovery,
                        recoveries,
                        admission,
                        native_rotation,
                        settings: portable_settings(&node, contact)?,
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

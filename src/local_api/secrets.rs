use base64::{Engine as _, engine::general_purpose::STANDARD};
use zeroize::Zeroizing;

use crate::{
    native_node_replacement::{PauseRejected, portable_settings, read_or_default},
    node_backup::{NodeBackup, PortableNode, ReplacementPackage},
    recovery_card::{PlaintextPaperConfirmation, RecoveryCard},
};

use super::*;

const ARCHIVE_LIMIT: usize = (MAX_FRAME_BYTES - 1024) / 4 * 3;

// Argon2 deliberately consumes substantial memory. A connection limit alone
// is not an adequate bound on concurrent recovery/backup operations.
static SECRET_WORKER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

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

fn encode_archive(text: &str) -> ApiResult<LocalApiSecret> {
    if text.len() > ARCHIVE_LIMIT {
        return Err(error(
            Code::InvalidArgument,
            "backup is too large for a LocalAPI control frame",
        ));
    }
    Ok(STANDARD.encode(text.as_bytes()).into())
}

pub(super) async fn export_backup(
    client: &NativeClient,
    passphrase: RecoveryPassphrase,
) -> ApiResult {
    let text = encrypted_backup(client, passphrase).await?;
    Ok(Response::Backup {
        bytes_b64: encode_archive(&text)?,
    })
}

async fn encrypted_backup(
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
                        operations: read_or_default(&node.directory.join("device.operations"))?,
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

/// Session 0 can prepare portable encrypted bytes without receiving a path.
pub async fn prepare_host_backup(
    client: &NativeClient,
    passphrase: RecoveryPassphrase,
) -> ApiResult<LocalApiSecret> {
    let envelope = encrypted_backup(client, passphrase).await?;
    // The compact cryptographic envelope is printable ASCII JSON. Account
    // for the extra JSON string escaping and the outer response framing.
    let escapes = envelope
        .bytes()
        .filter(|byte| matches!(*byte, b'"' | b'\\'))
        .count();
    if envelope.len() + escapes > MAX_FRAME_BYTES - 1024 {
        return Err(invalid("backup is too large for a UserControl frame"));
    }
    Ok(envelope)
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
    let envelope = encrypted_backup(client, passphrase).await?;
    tokio::task::spawn_blocking(move || write_backup(&path, &envelope))
        .await
        .map_err(|_| error(Code::Internal, "backup writer stopped"))?
}

impl LocalApiServer {
    pub(super) async fn import_backup(
        &self,
        bytes: &str,
        passphrase: RecoveryPassphrase,
    ) -> ApiResult {
        validate_passphrase(&passphrase)?;
        let worker = reserve_worker()?;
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
        let bytes = Zeroizing::new(bytes.to_owned());
        let handle = tokio::runtime::Handle::current();
        let imported = tokio::task::spawn_blocking(move || {
            let _worker = worker;
            // Reserve enough for the complete decoded archive so the decoder
            // never needs to reallocate a partially filled wiping buffer.
            if bytes.len() > ARCHIVE_LIMIT.div_ceil(3) * 4 {
                return Err(invalid(
                    "portable backup exceeds the LocalAPI archive limit",
                ));
            }
            let mut archive = Zeroizing::new(Vec::with_capacity(bytes.len().div_ceil(4) * 3));
            STANDARD
                .decode_vec(bytes.as_bytes(), &mut archive)
                .map_err(|_| invalid("invalid backup base64"))?;
            let text =
                std::str::from_utf8(&archive).map_err(|_| invalid("invalid encrypted backup"))?;
            handle
                .block_on(NativeClient::restore_node_replacement(
                    text,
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

    pub(super) async fn export_replacement(&self, passphrase: RecoveryPassphrase) -> ApiResult {
        validate_passphrase(&passphrase)?;
        let worker = reserve_worker()?;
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
        let encoded = tokio::task::spawn_blocking(move || {
            let _worker = worker;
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
            if archive
                .metadata()
                .map_err(|_| error(Code::Internal, "could not inspect replacement staging"))?
                .len()
                > ARCHIVE_LIMIT as u64
            {
                return Err(invalid(
                    "replacement archive exceeds the LocalAPI frame limit",
                ));
            }
            let text = Zeroizing::new(std::fs::read_to_string(&archive).map_err(|_| {
                error(
                    Code::Internal,
                    "could not read the encrypted replacement archive",
                )
            })?);
            encode_archive(&text)
        })
        .await
        .map_err(|_| error(Code::Internal, "replacement export worker stopped"))??;
        Ok(Response::AdminAction {
            result: LocalApiAdminResult::ReplacementExport { bytes_b64: encoded },
        })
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

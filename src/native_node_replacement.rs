//! Stop/export/import/qualify/finalize a complete logical node. An imported
//! snapshot cannot start ordinary service until a current peer exchange has
//! verified its effective authorization. Source resumption is always explicit.
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use iroh::EndpointAddr;
use miocube_core::membership_view::ReplacementWork;
use p2panda_core::{Hash, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::{
    admission_proof::{AdmissionScope, AdmissionSecret},
    device_operation::PortableHistory,
    encrypted_envelope,
    management_auth::NetworkAnchor,
    native_client::{ClientError, NativeClient, NativeClientRuntime, secret_job},
    native_files::{PrivateReplacement, sync_directory},
    native_migration::{active_node_directory, marker_present},
    native_network::{CredentialFile, NativeNetwork, NodeFileKind},
    native_services::{NativeServices, PolicyCommits},
    node_backup::{
        MAX_NODE_BACKUP_FILE_LEN, NodeBackup, PortableContact, PortableNode, PortableSettings,
        PortableTransport, ReplacementPackage, ReplacementReceipt, RestoredNode, Retirement,
        SourceRuntime,
    },
    resources::{ContactClass, Resource, ResourceConfig, ResourceEndpoint, ResourceUse},
    service_protocol::MemberSyncMode,
};

pub(crate) const SOURCE: &str = "replacement.source";
pub(crate) const RESTORED: &str = "replacement.restore";
pub(crate) const CODES_STOPPED: &str = "replacement.precodes-stopped";
pub(crate) const RETIRED: &str = "replacement.retired";
pub(crate) const SETTINGS: &str = "replacement.settings";

#[derive(Serialize, Deserialize)]
struct SourcePause {
    package: ReplacementPackage,
    settings: PortableSettings,
}

fn read_pause(source: &Path) -> Result<Option<SourcePause>, ClientError> {
    let path = source.join(SOURCE);
    if !marker_present(&path)? {
        return Ok(None);
    }
    #[cfg(all(test, unix))]
    crate::native_files::faults::Fault::ReadPause.check(&path)?;
    let pause: SourcePause = serde_json::from_slice(&fs::read(path)?)?;
    pause.package.verify()?;
    pause.settings.contact.validate()?;
    Ok(Some(pause))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PauseRejected {
    #[error(
        "finish migration and any required old-network departure confirmation or delivery before replacement"
    )]
    Migration,
    #[error("admissions are not ready for replacement")]
    Admissions(#[source] ClientError),
    #[error("source is not ready for replacement")]
    NotReady(#[source] ClientError),
    #[error("could not snapshot the replacement source")]
    Snapshot(#[from] ClientError),
    #[error("could not publish the replacement source pause")]
    Absent(#[source] io::Error),
}

/// Both errors require retirement. Neither permits exporting the archive.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PauseUnconfirmed {
    #[error("replacement source pause is visible but durability could not be confirmed")]
    Published(#[source] io::Error),
    #[error("could not verify the replacement source pause; inspect the source before retrying")]
    Unknown(#[source] ClientError),
}

/// Keep migration excluded until the host has taken its running generation.
#[must_use]
pub(crate) struct PauseTransition<'a> {
    _migration: tokio::sync::MutexGuard<'a, ()>,
    outcome: Result<PathBuf, PauseUnconfirmed>,
}

impl PauseTransition<'_> {
    pub(crate) fn into_source(self) -> Result<PathBuf, PauseUnconfirmed> {
        self.outcome
    }
}

enum Publication {
    Durable,
    Absent(io::Error),
    Unconfirmed(PauseUnconfirmed),
}

fn publish_pause(source: &Path, pause: &SourcePause) -> Publication {
    let publication = serde_json::to_vec(pause)
        .map_err(io::Error::other)
        .and_then(|bytes| PrivateReplacement::stage(&source.join(SOURCE), &bytes))
        .and_then(PrivateReplacement::publish_new);
    let (published, error) = match publication {
        Ok(()) => match sync_directory(source) {
            Ok(()) => return Publication::Durable,
            Err(error) => (true, error),
        },
        Err(error) => (false, error),
    };
    // Even a failed no-overwrite publication may find a prior pause. Only
    // confirmed absence *before* publication lets the host keep running.
    let reason = match read_pause(source) {
        Ok(None) if !published => return Publication::Absent(error),
        Ok(Some(saved)) if saved.package == pause.package => {
            return Publication::Unconfirmed(PauseUnconfirmed::Published(error));
        }
        Ok(None) => "published pause disappeared".to_owned(),
        Ok(Some(_)) => "different replacement package".to_owned(),
        Err(read) => read.to_string(),
    };
    Publication::Unconfirmed(PauseUnconfirmed::Unknown(
        format!("pause publication failed ({error}); readback: {reason}").into(),
    ))
}

fn anchor_bytes(network: NetworkAnchor) -> Vec<u8> {
    let mut anchor = network.root.as_bytes().to_vec();
    anchor.extend_from_slice(network.genesis.as_bytes());
    anchor
}

/// Inspect the stopped source without opening its store or starting a runtime.
pub(crate) fn replacement_paused(source: &Path) -> Result<bool, ClientError> {
    let retired = marker_present(&source.join(RETIRED))?;
    let Some(pause) = read_pause(source)? else {
        if retired {
            return Err("retired replacement has no source pause".into());
        }
        return Ok(false);
    };
    if retired {
        // Finalization retains both markers but removes the identity files.
        let receipt: ReplacementReceipt = serde_json::from_slice(&fs::read(source.join(RETIRED))?)?;
        receipt.verify(&pause.package)?;
    } else {
        let key = CredentialFile::NodeKey.read::<32>(source)?;
        if SigningKey::from_bytes(&key).verifying_key() != pause.package.identity
            || fs::read(source.join("network.anchor"))? != anchor_bytes(pause.package.network)
        {
            return Err("paused replacement identity changed".into());
        }
    }
    Ok(true)
}

fn restored(node: &NativeNetwork) -> Result<Option<RestoredNode>, ClientError> {
    let state: RestoredNode = match std::fs::read(node.directory.join(RESTORED)) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Older known backup directories predate the restore marker.
            // Opening one must establish the same durable quarantine as an
            // explicit import, rather than treating its snapshot as current.
            let version = match std::fs::read(node.directory.join("backup.version")) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            if version != b"miocube node backup 1\n" {
                return Err("invalid node backup version".into());
            }
            let state =
                RestoredNode::new(ReplacementPackage::new(node.status().node_id, node.anchor));
            crate::native_files::write_private_atomic(
                &node.directory.join(RESTORED),
                &serde_json::to_vec(&state)?,
            )?;
            return Ok(Some(state));
        }
        Err(e) => return Err(e.into()),
    };
    state.verify(node.status().node_id, node.anchor)?;
    Ok(Some(state))
}
/// Commit restoration safety before exposing either public Native opener.
/// Return whether current-peer qualification has already completed.
pub(crate) async fn prepare_for_open(node: &NativeNetwork) -> Result<bool, ClientError> {
    let Some(state) = restored(node)? else {
        return Ok(true);
    };
    let stopped = match std::fs::read(node.directory.join(CODES_STOPPED)) {
        Ok(bytes) => bytes.as_slice() == state.package.id.as_bytes(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if !stopped {
        // Signed peer history cannot establish continuity of private issuer
        // counters. Stop every inherited code before any qualification can
        // enable this copy, including older copies with an existing receipt.
        sqlx::query("UPDATE precodes SET stopped=1")
            .execute(&node.store.pool)
            .await?;
        // Publish only after the durable database update. This package-bound
        // local marker lets later fresh codes survive normal qualified reopen.
        crate::native_files::write_private_atomic(
            &node.directory.join(CODES_STOPPED),
            state.package.id.as_bytes(),
        )?;
    }
    Ok(state.receipt.is_some())
}

/// One qualification owner for the live runtime and any explicit SDK request.
pub(crate) struct ReplacementQualification {
    pub(crate) node: Arc<Mutex<NativeNetwork>>,
    pub(crate) services: Arc<Mutex<NativeServices>>,
    pub(crate) policy: Arc<PolicyCommits>,
    pub(crate) resources: Arc<ResourceEndpoint>,
    pub(crate) removal_commits: tokio_util::task::TaskTracker,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) recovery_saved: Arc<AtomicBool>,
    pub(crate) operation: Mutex<()>,
}

impl ReplacementQualification {
    pub(crate) async fn run(self: Arc<Self>) {
        const RETRY: Duration = Duration::from_secs(5);
        let mut last = None;
        loop {
            match self.work().await {
                Ok(None) => return,
                Ok(Some(ReplacementWork::RedeemGuest)) => {
                    if self.complete(None, ContactClass::Background).await.is_ok() {
                        return;
                    }
                }
                Ok(Some(ReplacementWork::CheckMembers(peers))) => {
                    let peers = peers
                        .into_iter()
                        .filter_map(|peer| iroh::EndpointId::from_bytes(peer.as_bytes()).ok());
                    if let Some(peer) = crate::service_protocol::next_member_sync_peer(peers, last)
                    {
                        last = Some(peer);
                        if self
                            .complete(Some(EndpointAddr::new(peer)), ContactClass::Background)
                            .await
                            .is_ok()
                        {
                            return;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read replacement authorization work")
                }
            }
            tokio::time::sleep(RETRY).await;
        }
    }

    async fn work(&self) -> Result<Option<ReplacementWork>, ClientError> {
        if self.ready.load(Ordering::Acquire) {
            return Ok(None);
        }
        let node = self.node.lock().await;
        loop {
            let cursor = node.store.changes.cursor();
            let status = NativeClientRuntime::read_status(
                &node,
                self.recovery_saved.load(Ordering::Acquire),
                self.ready.load(Ordering::Acquire),
            )
            .await;
            let guest = self.services.lock().await.local_guest_status(&node)?;
            if cursor == node.store.changes.cursor() {
                return Ok(status
                    .stage_facts(guest.map(|status| status.phase))
                    .replacement_work(status.node.node_id, &status.node.members));
            }
        }
    }

    async fn complete(
        &self,
        contact: Option<EndpointAddr>,
        class: ContactClass,
    ) -> Result<Value, ClientError> {
        let _operation = self.operation.lock().await;
        {
            let node = self.node.lock().await;
            let state = restored(&node)?.ok_or("not a restored replacement")?;
            if let Some(receipt) = state.receipt {
                if !self.ready.load(Ordering::Acquire) {
                    // A previous directory flush may have returned an error
                    // after publication. Complete durability before unblocking.
                    sync_directory(&node.directory)?;
                    self.current_access(&node).await?;
                    self.publish_ready(&node);
                }
                return Ok(json!({"ready":true,"receipt":receipt,"reused":true}));
            }
        }

        match self.work().await? {
            Some(ReplacementWork::RedeemGuest) => {
                self.policy.redeem_guest(&self.resources).await?;
            }
            Some(ReplacementWork::CheckMembers(_)) => {
                let contact = contact.ok_or("no current member to verify this replacement")?;
                let deadline = self.resources.contact_deadline();
                // An automatic identity-only probe must not put an explicit
                // caller with fresh route hints into foreground backoff.
                let (connection, attempt) = self
                    .resources
                    .connect_data_attempt(
                        contact,
                        crate::service_policy::POLICY_ALPN,
                        class,
                        deadline,
                    )
                    .await?;
                attempt.succeeded();
                drop(attempt);
                let result = crate::native_services::sync_member(
                    &connection,
                    &self.policy,
                    MemberSyncMode::Full,
                    deadline.into(),
                    &self.removal_commits,
                )
                .await;
                connection.close(0u32.into(), b"replacement authorization check ended");
                result?;
            }
            None => return Err("restored authorization is no longer eligible".into()),
        }

        let node = self.node.lock().await;
        let access = self.current_access(&node).await?;
        let mut state = restored(&node)?.ok_or("replacement state disappeared")?;
        let receipt = ReplacementReceipt::sign(
            state.package.clone(),
            state.destination,
            access.auth.tips(),
            &node.node_key,
        )?;
        state.receipt = Some(receipt.clone());
        crate::native_files::write_private_atomic(
            &node.directory.join(RESTORED),
            &serde_json::to_vec(&state)?,
        )?;
        self.publish_ready(&node);
        Ok(json!({"ready":true,"receipt":receipt,"reused":false,
            "scope":"verified and saved from this contact; no global latest-state or physical single-instance claim"}))
    }

    async fn current_access(
        &self,
        node: &NativeNetwork,
    ) -> Result<crate::service_policy::ServiceAccess, ClientError> {
        let services = self.services.lock().await;
        let access = services.access(node).await?;
        let authorized = match services.local_guest_status(node)? {
            Some(status) => status.phase == crate::service_policy::GuestPhase::Active,
            None => access.member(access.local),
        };
        if !authorized {
            return Err("restored authorization is no longer valid".into());
        }
        Ok(access)
    }

    fn publish_ready(&self, node: &NativeNetwork) {
        self.ready.store(true, Ordering::Release);
        node.store.changes.publish();
    }
}

async fn export_paused(
    source: &Path,
    destination: &Path,
    passphrase: &str,
) -> Result<Value, ClientError> {
    #[cfg(windows)]
    let source_directory = source.canonicalize()?;
    #[cfg(windows)]
    let source = source_directory.as_path();
    #[cfg(windows)]
    let _machine_state = crate::windows_service::config::verify_replacement_source(source)?;
    if marker_present(&source.join(RETIRED))? {
        return Err("replacement source is already retired".into());
    }
    let pause = read_pause(source)?.ok_or("missing replacement source pause")?;
    // A visible marker may be the result of a failed directory flush. Never
    // start a snapshot until this attempt has made the pause durable.
    sync_directory(source)?;
    let node = NativeNetwork::open_migration_context(source).await?;
    let result = async {
        if node.status().node_id != pause.package.identity || node.anchor != pause.package.network {
            return Err("paused replacement identity changed".into());
        }
        let services = crate::native_services::NativeServices::load(&node).await?;
        let bundle = services.snapshot(&node).await?;
        let auth = services.access(&node).await?.auth;
        let recovery: Value = match std::fs::read(node.directory.join("client.recovery-save")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"exported":false,"saved":false}),
            Err(e) => return Err(e.into()),
        };
        let invitation = crate::client_contact::load_invitation(&node)?;
        let operations = crate::native_device_management::load(&node)?;
        let custody = read_or_default(&node.directory.join("credential.custody"))?;
        let recoveries=node.store.export_recovery_evidence().await?;
        let (admission,native_rotation)=crate::native_control_backup::export(&node).await?;
        let pending_records=node.store.unapplied_records().await?;
        let recovery_intent=node.recovery.map(|binding| {
            let proof=recoveries.iter().find(|p|p.target==node.status().node_id && p.attempt==binding.attempt);
            crate::management_recovery_wire::RecoveryIntent {contact:binding.contact,attempt:binding.attempt,
                authorization:proof.and_then(|p|p.authorization),complete:proof.is_some_and(|p|p.phase==3)}
        });
        let signed_network_policy =
            crate::native_network_policy::load_signed_policy_from_db(node.management_pool())
                .await?;
        let backup = NodeBackup { package: pause.package.clone(), node: PortableNode {
            key: *node.node_key.as_bytes(), network: node.anchor, history: PortableHistory { records: bundle.management, operations },pending_records,
            authorization: auth.authorization_origin_at(node.status().node_id, &auth.tips(), false),
            generation: node.scope.secret_generation(), secret: node.secret.as_ref().map(|s| *s.saved_bytes()),
            device_naming: node.device_naming.clone(),
            genesis_seed: if node.directory.join("genesis.credential").exists() {
                Some(*node.saved_genesis_credential()?.root.as_bytes())
            } else {
                None
            },
            recovery_exported: recovery["exported"].as_bool().unwrap_or(false),
            recovery_saved: recovery["saved"].as_bool().unwrap_or(false), complete_invitation: invitation,
            services: bundle.services, guest: services.guest, custody,
            recovery:recovery_intent,recoveries,admission,native_rotation,signed_network_policy,settings: pause.settings,
        }};
        let destination = destination.to_owned();
        let passphrase = Zeroizing::new(passphrase.to_owned());
        secret_job(move || {
            let text = backup.export_encrypted(&passphrase)?;
            crate::native_files::write_private_new_atomic(&destination, text.as_bytes())?;
            Ok(json!({"package":backup.package,"saved":true,"source_stopped":true,
                "warning":"complete node backup contains identity, admission and any held genesis secrets; share the passphrase separately"}))
        }).await
    }.await;
    node.close().await;
    result
}

pub(crate) fn read_or_default<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> Result<T, ClientError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn portable_settings(node: &NativeNetwork) -> Result<PortableSettings, ClientError> {
    let saved = read_or_default::<Option<PortableSettings>>(&node.directory.join(SETTINGS))?;
    let config = node.resource_configuration()?;
    let contact = PortableContact {
        relays: config
            .relay_map(ResourceUse::DataRelay)?
            .urls::<Vec<_>>()
            .into_iter()
            .map(|url| url.to_string())
            .collect(),
    };
    contact.validate()?;
    Ok(PortableSettings {
        source: SourceRuntime::Native,
        native: Some(serde_json::to_value(&config)?),
        browser: saved.and_then(|settings| settings.browser),
        contact,
        transport: PortableTransport {
            business_channel: config.business_channel.clone(),
            congestion_control: config.congestion_control,
        }
        .resolve(None, None)?,
        path_selection: config.path_selection.clone(),
        maintenance: serde_json::to_value(&config.maintenance)?,
    })
}

impl NativeClient {
    /// Rejection leaves the running generation with its host. Every returned
    /// transition must be retired, even if its export source is unconfirmed.
    pub(crate) async fn pause_for_replacement(&self) -> Result<PauseTransition<'_>, PauseRejected> {
        let migration = self.migration.transition.lock().await;
        if self.migration_progress().is_some_and(|progress| {
            progress
                .source_exit
                .replacement_readiness(progress.switched, progress.preparation_ended())
                != crate::migration_progress::ReplacementReadiness::Ready
        }) {
            return Err(PauseRejected::Migration);
        }
        let runtime = self.runtime();
        runtime.require_ready().map_err(PauseRejected::NotReady)?;
        let node = runtime.node.lock().await;
        node.store
            .ensure_admissions_open()
            .await
            .map_err(|error| PauseRejected::Admissions(error.into()))?;
        let pause = SourcePause {
            package: ReplacementPackage::new(node.status().node_id, node.anchor),
            settings: portable_settings(&node)?,
        };
        let source = node.directory.clone();
        let publication = tokio::task::spawn_blocking(move || publish_pause(&source, &pause)).await;
        let outcome = match publication {
            Ok(Publication::Absent(error)) => return Err(PauseRejected::Absent(error)),
            Ok(Publication::Durable) => Ok(node.directory.clone()),
            Ok(Publication::Unconfirmed(error)) => Err(error),
            Err(error) => Err(PauseUnconfirmed::Unknown(error.into())),
        };
        Ok(PauseTransition {
            _migration: migration,
            outcome,
        })
    }

    /// Pause this source, join all services/endpoints, then export one coherent
    /// logical snapshot. This consumes the running host and publishes no Leave.
    pub async fn prepare_node_replacement(
        self,
        destination: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<Value, ClientError> {
        let destination = destination.as_ref();
        let prepared = async {
            encrypted_envelope::validate_passphrase(passphrase)?;
            if destination.symlink_metadata().is_ok() {
                return Err("backup destination already exists".into());
            }
            Ok::<_, ClientError>(self.pause_for_replacement().await?.into_source()?)
        }
        .await;
        // A failed close/export leaves a paused, retained source. Neither side
        // is unconditionally reopened after a partial handoff.
        let closed = self.close().await;
        let source = prepared?;
        closed?;
        export_paused(&source, destination, passphrase).await
    }

    /// Resume only the export of an already stopped source, without running
    /// its network identity. A failed destination save can be retried safely.
    pub async fn retry_node_replacement_backup(
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<Value, ClientError> {
        encrypted_envelope::validate_passphrase(passphrase)?;
        export_paused(
            &active_node_directory(source.as_ref())?,
            destination.as_ref(),
            passphrase,
        )
        .await
    }

    pub async fn restore_node_replacement(
        backup: &str,
        target: impl AsRef<Path>,
        bind: Ipv4Addr,
        passphrase: &str,
    ) -> Result<Self, ClientError> {
        encrypted_envelope::validate_passphrase(passphrase)?;
        if backup.len() > MAX_NODE_BACKUP_FILE_LEN {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "node backup is too large").into(),
            );
        }
        let backup = Zeroizing::new(backup.to_owned());
        let passphrase = Zeroizing::new(passphrase.to_owned());
        let (backup, verified) =
            secret_job(move || Ok(NodeBackup::import_for_restore(&backup, &passphrase)?)).await?;
        let node = import_native(&backup, verified, target.as_ref()).await?;
        drop(backup);
        Self::start(node, bind).await
    }

    /// Read at most one bounded encrypted archive from a user-selected file.
    pub async fn restore_node_replacement_from(
        backup: impl AsRef<Path>,
        target: impl AsRef<Path>,
        bind: Ipv4Addr,
        passphrase: &str,
    ) -> Result<Self, ClientError> {
        encrypted_envelope::validate_passphrase(passphrase)?;
        let path = backup.as_ref().to_owned();
        let passphrase = Zeroizing::new(passphrase.to_owned());
        let (backup, verified) = secret_job(move || {
            // A rejected input file may be an old plaintext backup.
            let mut bytes = Zeroizing::new(Vec::new());
            fs::File::open(path)?
                .take(MAX_NODE_BACKUP_FILE_LEN as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_NODE_BACKUP_FILE_LEN {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidData, "node backup is too large").into(),
                );
            }
            Ok(NodeBackup::import_for_restore(
                std::str::from_utf8(&bytes)?,
                &passphrase,
            )?)
        })
        .await?;
        let node = import_native(&backup, verified, target.as_ref()).await?;
        drop(backup);
        Self::start(node, bind).await
    }

    /// Complete only after a current peer has verified this restored identity.
    /// Hosts normally let the running node retry its saved qualification work.
    pub async fn complete_node_replacement(
        &self,
        contact: EndpointAddr,
    ) -> Result<Value, ClientError> {
        self.runtime()
            .replacement_qualification
            .complete(Some(contact), ContactClass::Foreground)
            .await
    }

    /// Read the same durable receipt after qualification, including after restart.
    pub async fn replacement_receipt(&self) -> Result<ReplacementReceipt, ClientError> {
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let state = restored(&node)?.ok_or("not a restored replacement")?;
        Ok(state
            .qualified_receipt(node.status().node_id, node.anchor)?
            .clone())
    }

    pub async fn node_replacement_status(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let node = client_runtime.node.lock().await;
        Ok(
            json!({"restoration":restored(&node)?,"ready":client_runtime.replacement_ready.load(Ordering::Acquire),
            "scope":"local state; a restored snapshot requires a current authorized peer before ordinary use"}),
        )
    }

    /// The target's signed success receipt authorizes cleanup of this paused
    /// source's known node materials. It never signs Leave/Remove.
    pub fn finalize_node_replacement(
        source: impl AsRef<Path>,
        receipt: &ReplacementReceipt,
    ) -> Result<Value, ClientError> {
        let source_directory = active_node_directory(source.as_ref())?;
        #[cfg(windows)]
        let source_directory = source_directory.canonicalize()?;
        let source = source_directory.as_path();
        #[cfg(windows)]
        let _machine_state = crate::windows_service::config::verify_replacement_source(source)?;
        let prior = if marker_present(&source.join(RETIRED))? {
            Some(serde_json::from_slice(&fs::read(source.join(RETIRED))?)?)
        } else {
            None
        };
        let pause = read_pause(source)?.ok_or("missing replacement source pause")?;
        let already_finalized =
            receipt.retirement(&pause.package, prior.as_ref())? == Retirement::ResumeCleanup;
        if !already_finalized {
            replacement_paused(source)?;
            // Publish the non-secret tombstone first. Retrying cleanup remains
            // possible after a partial delete, while ordinary open stays blocked.
            crate::native_files::write_private_new_atomic(
                &source.join(RETIRED),
                &serde_json::to_vec(receipt)?,
            )?;
        }
        sync_directory(source)?;
        let mut removed = Vec::new();
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if NodeFileKind::classify(&name).is_some_and(NodeFileKind::retire)
                && entry.file_type()?.is_file()
            {
                std::fs::remove_file(entry.path())?;
                removed.push(name);
            }
        }
        crate::native_files::sync_directory(source)?;
        Ok(
            json!({"source_retired":true,"already_finalized":already_finalized,"removed_material_files":removed,
            "network_departure_published":false,"target_identity":pause.package.identity}),
        )
    }

    /// Explicit failure recovery. The caller confirms that no restored target
    /// has been activated; this does not establish a global single-instance lock.
    pub fn abort_node_replacement(
        source: impl AsRef<Path>,
        package: Hash,
        target_not_activated: bool,
    ) -> Result<(), ClientError> {
        let source_directory = active_node_directory(source.as_ref())?;
        let source = source_directory.as_path();
        if !target_not_activated || marker_present(&source.join(RETIRED))? {
            return Err("target activation must be ruled out before source resumption".into());
        }
        let pause = read_pause(source)?.ok_or("missing replacement source pause")?;
        replacement_paused(source)?;
        if pause.package.id != package {
            return Err("different replacement operation".into());
        }
        std::fs::remove_file(source.join(SOURCE))?;
        crate::native_files::sync_directory(source)?;
        Ok(())
    }
}

// The Browser's saved Configuration has legacy all-purpose denials alongside
// the typed ResourcePermissions. The effective common grants are in contact.
#[derive(Default, Deserialize)]
#[serde(default)]
struct BrowserDenials {
    disabled: BTreeSet<String>,
    resource_permissions: BrowserResourceDenials,
    member_data_relay_disabled: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct BrowserResourceDenials {
    disabled: BTreeSet<(String, ResourceUse)>,
    disabled_uses: BTreeSet<ResourceUse>,
}

fn native_configuration(settings: &PortableSettings) -> Result<ResourceConfig, ClientError> {
    let mut config: ResourceConfig = settings
        .native
        .clone()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    if settings.native.is_none() || settings.source == crate::node_backup::SourceRuntime::Browser {
        // Keep effective Native-only resources. The Browser's current common
        // contact policy becomes an explicit allow-list rather than falling
        // back to old defaults or an earlier Native permission snapshot.
        let selected = config
            .replacement
            .as_ref()
            .unwrap_or(&config.defaults.resources);
        let mut native_only = Vec::new();
        for resource in selected {
            let mut uses = BTreeSet::new();
            if resource.uses.contains(&ResourceUse::Observation)
                && config.allows(&resource.url, ResourceUse::Observation)
            {
                uses.insert(ResourceUse::Observation);
            }
            if resource.uses.contains(&ResourceUse::Lookup)
                && config.allows(&resource.url, ResourceUse::Lookup)
            {
                uses.insert(ResourceUse::Lookup);
            }
            if resource.uses.contains(&ResourceUse::Signaling)
                && config.allows(&resource.url, ResourceUse::Signaling)
            {
                uses.insert(ResourceUse::Signaling);
            }
            if !uses.is_empty() {
                native_only.push(Resource {
                    url: resource.url.clone(),
                    uses,
                    limitation: resource.limitation.clone(),
                });
            }
        }
        let mut resources = settings
            .contact
            .relays
            .iter()
            .map(|url| Resource {
                url: url.clone(),
                uses: BTreeSet::from([ResourceUse::DataRelay]),
                limitation: "restored effective relay permission".into(),
            })
            .collect::<Vec<_>>();
        resources.extend(native_only);
        config.replacement = Some(resources);
        // Discard stale Native contact policy, not the current Browser denials.
        config
            .disabled
            .retain(|(_, usage)| matches!(usage, ResourceUse::Observation | ResourceUse::Lookup));
        config
            .disabled_uses
            .retain(|usage| matches!(usage, ResourceUse::Observation | ResourceUse::Lookup));
        if let Some(browser) = &settings.browser {
            let browser = BrowserDenials::deserialize(browser)?;
            let mut denied = browser.resource_permissions.disabled;
            for value in browser.disabled {
                denied.extend(
                    [
                        ResourceUse::Observation,
                        ResourceUse::Lookup,
                        ResourceUse::Signaling,
                        ResourceUse::DataRelay,
                    ]
                    .map(|usage| (value.clone(), usage)),
                );
            }
            // Browser ICE also accepts the compact stun:host spelling; Native
            // resources use stun://host. Preserve the denial across spellings.
            config
                .disabled
                .extend(denied.iter().filter_map(|(url, usage)| {
                    let authority = url.strip_prefix("stun:")?;
                    (!authority.starts_with("//")).then(|| (format!("stun://{authority}"), *usage))
                }));
            config.disabled.extend(denied);
            config
                .disabled_uses
                .extend(browser.resource_permissions.disabled_uses);
            if let Some(disabled) = browser.member_data_relay_disabled {
                config.member_data_relay_disabled = disabled;
            }
        }
        config.path_selection = settings.path_selection.clone();
        if !settings.maintenance.is_null() {
            config.maintenance = serde_json::from_value(settings.maintenance.clone())?;
        }
    }
    let transport = settings.transport.resolve(None, None)?;
    config.business_channel = transport.business_channel;
    config.congestion_control = transport.congestion_control;
    Ok(config)
}

#[cfg(not(windows))]
fn create_restore_staging(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(windows)]
mod restore_staging {
    use std::{
        ffi::c_void,
        fs::{File, OpenOptions},
        io,
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::Path,
        ptr::null_mut,
    };

    use windows::{
        Win32::{
            Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE, HLOCAL, LocalFree},
            Security::{
                ACE_HEADER, ACL,
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
                },
                DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
                GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation,
                OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
                SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
            },
            Storage::FileSystem::{
                CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
                GetVolumeInformationByHandleW,
            },
            System::{
                SystemServices::FILE_PERSISTENT_ACLS,
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
        },
        core::{BOOL, PCWSTR, PWSTR},
    };

    #[derive(Default)]
    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Descriptor {
        fn from_sddl(sddl: &str) -> io::Result<Self> {
            let wide: Vec<_> = sddl.encode_utf16().chain(Some(0)).collect();
            let mut descriptor = Self::default();
            // SAFETY: the string is NUL-terminated and the descriptor output is writable.
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut descriptor.0,
                    None,
                )
            }
            .map_err(io::Error::other)?;
            Ok(descriptor)
        }

        fn read(file: &File) -> io::Result<Self> {
            let mut descriptor = Self::default();
            // SAFETY: file owns the live handle and descriptor owns the returned allocation.
            unsafe {
                GetSecurityInfo(
                    HANDLE(file.as_raw_handle()),
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    None,
                    None,
                    Some(&mut descriptor.0),
                )
            }
            .ok()
            .map_err(io::Error::other)?;
            Ok(descriptor)
        }

        fn owner(&self) -> io::Result<PSID> {
            let mut owner = PSID::default();
            let mut defaulted = BOOL::default();
            // SAFETY: the descriptor is live and both outputs are writable.
            unsafe { GetSecurityDescriptorOwner(self.0, &mut owner, &mut defaulted) }
                .map_err(io::Error::other)?;
            if owner.0.is_null() {
                return Err(insecure_staging());
            }
            Ok(owner)
        }

        fn dacl(&self) -> io::Result<*mut ACL> {
            let mut present = BOOL::default();
            let mut defaulted = BOOL::default();
            let mut dacl = null_mut();
            // SAFETY: the descriptor is live and all outputs are writable.
            unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted) }
                .map_err(io::Error::other)?;
            if !present.as_bool() || dacl.is_null() {
                return Err(insecure_staging());
            }
            Ok(dacl)
        }

        fn matches(&self, expected: &Self) -> io::Result<bool> {
            let mut control = 0;
            let mut revision = 0;
            let actual_owner = self.owner()?;
            let expected_owner = expected.owner()?;
            // SAFETY: the descriptor is live and both outputs are writable.
            unsafe { GetSecurityDescriptorControl(self.0, &mut control, &mut revision) }
                .map_err(io::Error::other)?;
            // SAFETY: the SID pointers borrow the two live descriptors.
            let owner_matches = unsafe { EqualSid(actual_owner, expected_owner) }.is_ok();
            if control & SE_DACL_PROTECTED.0 == 0 || !owner_matches {
                return Ok(false);
            }
            let actual = self.dacl()?;
            let expected = expected.dacl()?;
            // SAFETY: both ACL pointers borrow the descriptors, and each GetAce
            // returns an entry whose header gives its length.
            unsafe {
                if (*actual).AceCount != (*expected).AceCount {
                    return Ok(false);
                }
                for index in 0..u32::from((*actual).AceCount) {
                    let mut a: *mut c_void = null_mut();
                    let mut b: *mut c_void = null_mut();
                    GetAce(actual, index, &mut a).map_err(io::Error::other)?;
                    GetAce(expected, index, &mut b).map_err(io::Error::other)?;
                    let len = (*a.cast::<ACE_HEADER>()).AceSize as usize;
                    if len != (*b.cast::<ACE_HEADER>()).AceSize as usize
                        || std::slice::from_raw_parts(a.cast::<u8>(), len)
                            != std::slice::from_raw_parts(b.cast::<u8>(), len)
                    {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: both descriptor producers allocate with LocalAlloc.
                unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
            }
        }
    }

    fn process_user_sid() -> io::Result<String> {
        let token = {
            let mut token = HANDLE::default();
            // SAFETY: the output is writable and the token handle is transferred on success.
            unsafe {
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                    .map_err(io::Error::other)?;
                OwnedHandle::from_raw_handle(token.0)
            }
        };
        let handle = HANDLE(token.as_raw_handle());
        let mut bytes = 0u32;
        // SAFETY: a null buffer with zero capacity queries the required size.
        match unsafe { GetTokenInformation(handle, TokenUser, None, 0, &mut bytes) } {
            Err(error) if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            Err(error) => return Err(io::Error::other(error)),
            Ok(()) => return Err(io::Error::other("TokenUser returned no data")),
        }
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let mut sid = PWSTR::null();
        // SAFETY: storage is aligned for TOKEN_USER and large enough for the returned SID.
        // The converted string is NUL-terminated and allocated with LocalAlloc.
        unsafe {
            GetTokenInformation(
                handle,
                TokenUser,
                Some(storage.as_mut_ptr().cast()),
                bytes,
                &mut bytes,
            )
            .map_err(io::Error::other)?;
            let user = &*storage.as_ptr().cast::<TOKEN_USER>();
            ConvertSidToStringSidW(user.User.Sid, &mut sid).map_err(io::Error::other)?;
            let result = sid.to_string();
            LocalFree(Some(HLOCAL(sid.0.cast())));
            result.map_err(io::Error::other)
        }
    }

    fn insecure_staging() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "restore staging requires a protected owner-and-administrators DACL",
        )
    }

    fn create_directory(path: &Path, descriptor: &Descriptor) -> io::Result<()> {
        let wide = crate::native_files::win32_wide_path(path)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: the path is NUL-terminated and the attributes and descriptor are live.
        unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&attributes)) }
            .map_err(io::Error::other)
    }

    pub(super) fn create(path: &Path) -> io::Result<File> {
        let owner = process_user_sid()?;
        // Protect the directory from parent ACEs. Its own ACEs must propagate
        // to every child, including SQLite sidecars and subsequent node files.
        let expected = Descriptor::from_sddl(&format!(
            "O:{owner}D:P(A;OICI;FA;;;{owner})(A;OICI;FA;;;BA)"
        ))?;
        create_directory(path, &expected)?;
        let result = (|| {
            // Pin the verified directory against name replacement during writes.
            let file = OpenOptions::new()
                .access_mode(FILE_GENERIC_READ.0)
                .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
                .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
                .open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_dir()
                || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            {
                return Err(insecure_staging());
            }
            let mut flags = 0;
            // SAFETY: the handle is live and flags is a writable output.
            unsafe {
                GetVolumeInformationByHandleW(
                    HANDLE(file.as_raw_handle()),
                    None,
                    None,
                    None,
                    Some(&mut flags),
                    None,
                )
            }
            .map_err(io::Error::other)?;
            if flags & FILE_PERSISTENT_ACLS == 0 || !Descriptor::read(&file)?.matches(&expected)? {
                return Err(insecure_staging());
            }
            Ok(file)
        })();
        if result.is_err() {
            // No secret was written, and an unverified directory is not safe to traverse.
            let _ = std::fs::remove_dir(path);
        }
        result
    }

    #[cfg(test)]
    #[test]
    fn staging_and_published_secret_do_not_inherit_public_parent_acl() {
        use windows::Win32::{
            Security::{ACCESS_ALLOWED_ACE, IsWellKnownSid, WinBuiltinAdministratorsSid},
            System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
        };

        let base = tempfile::tempdir().unwrap();
        let parent = base.path().canonicalize().unwrap().join("shared");
        let public = Descriptor::from_sddl("D:P(A;OICI;FA;;;WD)").unwrap();
        create_directory(&parent, &public).unwrap();
        let staging = parent.join("staging");
        let target = parent.join("restored");
        let guard = create(&staging).unwrap();
        let staging_descriptor = Descriptor::read(&guard).unwrap();
        let owner = staging_descriptor.owner().unwrap();
        crate::native_network::write_private(&staging.join("node.key"), b"test material").unwrap();
        drop(guard);
        crate::native_network::publish_new_directory(&staging, &target, &parent).unwrap();

        let file = File::open(target.join("node.key")).unwrap();
        let descriptor = Descriptor::read(&file).unwrap();
        let acl = descriptor.dacl().unwrap();
        // SAFETY: the ACL is borrowed from descriptor. The two policy ACEs
        // must be allow ACEs for the owner and administrators, never Everyone.
        unsafe {
            assert_eq!((*acl).AceCount, 2);
            let mut allows_owner = false;
            let mut allows_admin = false;
            for index in 0..2 {
                let mut ace = null_mut();
                GetAce(acl, index, &mut ace).unwrap();
                let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                assert_eq!(u32::from((*ace).Header.AceType), ACCESS_ALLOWED_ACE_TYPE);
                let sid = PSID(std::ptr::addr_of_mut!((*ace).SidStart).cast());
                allows_owner |= EqualSid(sid, owner).is_ok();
                allows_admin |= IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool();
            }
            assert!(allows_owner && allows_admin);
        }
    }
}

async fn import_native(
    backup: &NodeBackup,
    verified: crate::management_auth::ManagementAuth,
    target: &Path,
) -> Result<NativeNetwork, ClientError> {
    #[cfg(windows)]
    let protected = crate::windows_service::config::is_protected_machine_path(target)?;
    #[cfg(windows)]
    if !protected {
        crate::windows_service::config::reject_machine_state_output(target)?;
    }
    if target.symlink_metadata().is_ok() {
        return Err("replacement target already exists".into());
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let resources = serde_json::to_vec(&native_configuration(&backup.node.settings)?)?;
    let mut parent_builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        parent_builder.mode(0o700);
    }
    parent_builder.recursive(true).create(parent)?;
    #[cfg(windows)]
    let absolute_parent = parent.canonicalize()?;
    #[cfg(windows)]
    let parent = absolute_parent.as_path();
    #[cfg(windows)]
    let absolute_target = parent.join(target.file_name().ok_or("replacement target has no name")?);
    #[cfg(windows)]
    let target = absolute_target.as_path();
    #[cfg(windows)]
    if protected {
        if !crate::windows_service::config::is_protected_machine_path(target)? {
            return Err("replacement target left the verified machine state directory".into());
        }
    } else {
        crate::windows_service::config::reject_machine_state_output(target)?;
    }
    let staging = parent.join(format!(".miocube-restore-{:032x}", rand::random::<u128>()));
    #[cfg(windows)]
    let staging_guard = if protected {
        crate::windows_service::config::create_protected_directory(&staging)?
    } else {
        restore_staging::create(&staging)?
    };
    #[cfg(not(windows))]
    create_restore_staging(&staging)?;
    let result = async {
        let n = &backup.node;
        let write = |name: &str, bytes: &[u8]| crate::native_network::write_private(&staging.join(name),bytes);
        CredentialFile::NodeKey.write(&staging, &n.key, false)?;
        write("network.anchor", &anchor_bytes(n.network))?;
        let contact = n.complete_invitation.as_ref().map(|i| i.address().id)
            .or_else(|| n.guest.as_ref().map(|g| g.issuer.id))
            .unwrap_or(iroh_base::EndpointId::from_bytes(n.identity().as_bytes())?);
        if n.recovery.is_none() {
            let own=n.admission.own_request.as_ref();
            let binding = crate::manual_admission::JoinBinding { invitation:crate::manual_admission::ManualInvitation {anchor:n.network,contact:own.map(|r|r.contact).unwrap_or(contact)},request_id:own.map(|r|r.request).unwrap_or_else(rand::random) };
            write("join.invitation", &binding.encode())?;
        }
        if let Some(seed) = &n.genesis_seed {
            let mut bytes = Zeroizing::new([0; 64]);
            bytes[..32].copy_from_slice(seed);
            bytes[32..].copy_from_slice(n.network.genesis.as_bytes());
            CredentialFile::GenesisCredential.write(&staging, &*bytes, false)?;
        }
        // SQLite derives WAL permissions from the database file. Establish its
        // mode before handing creation and subsequent writes to SQLite.
        write("management.sqlite", &[])?;
        let mut store = crate::management_store::ManagementStore::open(staging.join("management.sqlite"),n.network).await?;
        let store_result = async {
            store.apply_verified_history(&n.history.records, verified).await?;
            for (header,body) in &n.pending_records {store.ingest(&crate::management_record::ManagementRecord::new(header.clone(),body.as_deref())).await?;}
            store.apply_ready().await?;
            store.import_recovery_evidence(&n.recoveries).await?;
            crate::native_control_backup::import(&store,&staging,&n.admission,&n.native_rotation).await?;
            if let Some(secret) = &n.secret {
                let scope=AdmissionScope::new(*n.network.root.as_bytes(),n.generation);
                store.set_current_admission(&scope,&AdmissionSecret::from_saved(*secret)).await?;
                let mut bytes = Zeroizing::new([0; 40]);
                bytes[..8].copy_from_slice(&n.generation.to_be_bytes());
                bytes[8..].copy_from_slice(secret);
                write("admission.material", &*bytes)?;
            }
            if let Some(signed_policy) = &n.signed_network_policy {
                crate::native_network_policy::save_signed_policy_to_db(&store.pool, signed_policy)
                    .await?;
            }
            Ok::<_,ClientError>(())
        }.await;
        // No old precode counters are imported into a redeemable code table.
        // Signed membership/authorization remains; newly issued codes work.
        store.close().await;
        store_result?;
        if let Some(intent)=&n.recovery {
            let binding=crate::management_recovery::RecoveryBinding {contact:intent.contact,attempt:intent.attempt};
            write("recovery.binding",&binding.encode())?;
        }
        write("resources.json", &resources)?;
        write(SETTINGS, &serde_json::to_vec(&n.settings)?)?;
        write("services.records", &serde_json::to_vec(&n.services)?)?;
        if !n.device_naming.names.is_empty() {
            write(
                crate::native_network::DEVICE_NAMES,
                &n.device_naming.to_native_storage(n.identity())?,
            )?;
        }
        if let Some(guest) = &n.guest {
            let bytes = Zeroizing::new(guest.encode()?);
            let sealed = crate::native_services::seal_guest_invitation_bytes(&n.key, &bytes)?;
            write("services.guest-invitation", &sealed)?;
        }
        if let Some(invitation) = &n.complete_invitation {
            let bytes = Zeroizing::new(invitation.encode()?);
            let sealed = crate::client_contact::seal_invitation_bytes(&n.key, &bytes)?;
            write("client.invitation", &sealed)?;
        }
        write("client.recovery-save",&serde_json::to_vec(&json!({"genesis":n.network.genesis,"exported":n.recovery_exported,"saved":n.recovery_saved}))?)?;
        write("device.operations",&crate::native_device_management::encode_journal(n.network, &n.history.operations)?)?;
        write("credential.custody",&serde_json::to_vec(&n.custody)?)?;
        write(RESTORED,&serde_json::to_vec(&RestoredNode::new(backup.package.clone()))?)?;
        let node=NativeNetwork::open_migration_context(&staging).await?;
        let validation = async {
            crate::native_services::NativeServices::load(&node).await?;
            crate::native_device_management::validate_saved_operations(&staging,&node)?;
            crate::native_custody::validate(&node)?;
            Ok::<_,ClientError>(())
        }.await;
        node.close().await;
        validation?;
        crate::native_files::sync_directory(&staging)?;
        #[cfg(windows)]
        drop(staging_guard);
        crate::native_network::publish_new_directory(&staging,target,parent)?;
        crate::native_files::sync_directory(parent)?;
        Ok::<_,ClientError>(())
    }.await;
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result?;
    Ok(NativeNetwork::open(target).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELAY: &str = "https://data.example/";

    #[tokio::test]
    async fn reopened_target_completes_when_its_current_peer_returns() {
        let mut relay_config = iroh_relay::server::ServerConfig::default();
        relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
            Ipv4Addr::LOCALHOST,
            0,
        )));
        let relay = iroh_relay::server::Server::spawn(relay_config)
            .await
            .unwrap();
        let mut config = crate::native_pairing::test_delivery::local_resources();
        config.replacement = Some(vec![Resource {
            url: relay.http_url().unwrap().to_string(),
            uses: BTreeSet::from([ResourceUse::DataRelay]),
            limitation: "replacement qualification loopback relay".into(),
        }]);
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let peer_path = temp.path().join("peer");
        let target_path = temp.path().join("target");
        let owner =
            NativeClient::create_with_resources(&original, Ipv4Addr::LOCALHOST, config.clone())
                .await
                .unwrap();
        owner.mark_recovery_exported().await.unwrap();
        owner.acknowledge_recovery_saved().await.unwrap();
        let invitation = owner
            .issue_precode(crate::service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let peer =
            NativeClient::join_with_resources(&peer_path, &invitation, Ipv4Addr::LOCALHOST, config)
                .await
                .unwrap();
        assert_eq!(
            peer.request_admission(&invitation).await.unwrap(),
            crate::manual_admission::AdmissionStage::Complete
        );
        peer.close().await.unwrap();
        owner.close().await.unwrap();
        NativeNetwork::open(&original)
            .await
            .unwrap()
            .create_backup(&target_path)
            .await
            .unwrap();

        let target = NativeClient::open(&target_path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(!target.status().await.replacement_ready);
        assert!(target.invitation().await.is_err());
        target.close().await.unwrap();

        let target = NativeClient::open(&target_path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(!target.status().await.replacement_ready);
        let peer = NativeClient::open(&peer_path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut state = target.state_snapshot().await.unwrap();
            while !state.status.replacement_ready {
                state = target.observe_state(state.cursor).await.unwrap();
            }
        })
        .await
        .unwrap();
        target.replacement_receipt().await.unwrap();
        target.close().await.unwrap();
        peer.close().await.unwrap();

        let target = NativeClient::open(&target_path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(target.status().await.replacement_ready);
        target.replacement_receipt().await.unwrap();
        target.close().await.unwrap();
    }

    fn browser_settings(configuration: Value) -> PortableSettings {
        PortableSettings {
            source: SourceRuntime::Browser,
            native: None,
            browser: Some(configuration),
            transport: Default::default(),
            contact: PortableContact {
                // A portable contact grant cannot override an explicit denial.
                relays: vec![RELAY.into()],
            },
            path_selection: Default::default(),
            maintenance: Value::Null,
        }
    }

    #[tokio::test]
    async fn encrypted_history_over_pending_limit_reopens_in_order_before_qualification() {
        use crate::management_auth::ManagementExtension;
        use p2panda_auth::{
            Access, GroupsExtensionArgs,
            group::{GroupAction, GroupMember},
        };
        use p2panda_core::Header;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let archive = temp.path().join("package");
        let target = temp.path().join("target");
        let node = NativeNetwork::create(&source).await.unwrap();
        let pause = SourcePause {
            package: ReplacementPackage::new(node.status().node_id, node.anchor),
            settings: portable_settings(&node).unwrap(),
        };
        assert!(matches!(
            publish_pause(&source, &pause),
            Publication::Durable
        ));
        node.close().await;
        let password = "ordered history backup";
        export_paused(&source, &archive, password).await.unwrap();
        let mut backup =
            NodeBackup::import_encrypted(&fs::read_to_string(archive).unwrap(), password).unwrap();
        let root = SigningKey::from_bytes(backup.node.genesis_seed.as_ref().unwrap());
        let mut previous = backup.node.network.genesis;
        for index in 1..4098u128 {
            let header = Header::<ManagementExtension>::builder()
                .build(
                    &root,
                    ManagementExtension {
                        version: 1,
                        log_id: index.to_be_bytes(),
                        group: GroupsExtensionArgs {
                            group_id: root.verifying_key(),
                            dependencies: vec![previous],
                            action: GroupAction::Promote {
                                member: GroupMember::Individual(backup.package.identity),
                                access: Access::manage(),
                            },
                        },
                    },
                )
                .encode();
            previous = Hash::digest(&header);
            backup.node.history.records.push((header, None));
        }
        let encrypted = backup.export_encrypted(password).unwrap();
        let (backup, verified) = NodeBackup::import_for_restore(&encrypted, password).unwrap();
        let revision = verified.revision();
        let imported = import_native(&backup, verified, &target).await.unwrap();
        assert!(!prepare_for_open(&imported).await.unwrap());
        imported.close().await;
        let reopened = NativeNetwork::open(&target).await.unwrap();
        assert_eq!(reopened.store.authorization().revision(), revision);
        let originals = reopened
            .store
            .applied_records()
            .await
            .unwrap()
            .into_iter()
            .map(|record| record.into_parts())
            .collect::<Vec<_>>();
        assert_eq!(originals.len(), 4098);
        assert_eq!(originals, backup.node.history.records);
        assert!(reopened.store.unapplied_records().await.unwrap().is_empty());
        reopened.close().await;
    }

    #[tokio::test]
    async fn portable_resources_outlive_invitation_limits_and_old_platform_policy() {
        let temp = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(temp.path().join("node"))
            .await
            .unwrap();
        let mut config = ResourceConfig::default();
        config.replacement = Some(
            (20001..=20017)
                .map(|port| Resource {
                    url: format!("https://127.0.0.1:{port}/"),
                    uses: BTreeSet::from([ResourceUse::DataRelay]),
                    limitation: "test".into(),
                })
                .collect(),
        );
        config.business_channel.recovery_ms = 1500;
        node.save_resource_configuration(&config).unwrap();
        let mut settings = portable_settings(&node).unwrap();
        assert_eq!(settings.contact.relays.len(), 17);
        assert!(settings.contact.for_target(16).is_err());
        let restored = native_configuration(&settings).unwrap();
        assert_eq!(
            restored.relay_map(ResourceUse::DataRelay).unwrap().len(),
            17
        );
        assert_eq!(restored.business_channel.recovery_ms, 1500);
        settings.source = SourceRuntime::Browser;
        settings.transport.business_channel.recovery_ms = 2750;
        let restored = native_configuration(&settings).unwrap();
        assert_eq!(restored.business_channel.recovery_ms, 2750);
        node.close().await;
    }

    #[test]
    fn browser_global_data_relay_denial_does_not_disable_signaling() {
        let settings = browser_settings(json!({
            "relays": [],
            "disabled": [],
            "member_data_relay_disabled": false,
            "resource_permissions": {"disabled_uses": ["DataRelay", "Lookup"]}
        }));
        let config = native_configuration(&settings).unwrap();
        assert!(config.disabled_uses.contains(&ResourceUse::Lookup));
        assert!(config.disabled_uses.contains(&ResourceUse::DataRelay));
        assert!(!config.allows(RELAY, ResourceUse::DataRelay));
        assert!(!config.allows_member_data_relay());
        let signaling =
            iroh_base::CustomAddr::from_parts(crate::member_transport::TRANSPORT_ID, &[0; 32]);
        assert!(config.allows_member_contact_carrier(&signaling));
    }

    #[test]
    fn browser_per_url_denials_and_member_disable_survive_independently() {
        let settings = browser_settings(json!({
            "relays": [],
            "disabled": [],
            "member_data_relay_disabled": true,
            "resource_permissions": {
                "disabled": [
                    ["https://data.example.:443/old", "DataRelay"],
                    ["stun:stun.cloudflare.com", "Observation"]
                ]
            }
        }));
        let config = native_configuration(&settings).unwrap();
        assert!(config.disabled_uses.is_empty());
        assert!(!config.allows(RELAY, ResourceUse::DataRelay));
        assert!(!config.allows("stun://stun.cloudflare.com:3478/", ResourceUse::Observation));
        assert!(config.allows(
            "stun://global.stun.twilio.com:3478/",
            ResourceUse::Observation
        ));
        assert!(!config.allows_member_data_relay());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn machine_restore_and_offline_retry_and_finalize_use_sealed_credentials() {
        use crate::windows_service::config::{ServiceConfig, prepare_machine_data};

        // The production descriptors require an elevated Windows test token.
        let temp = tempfile::tempdir().unwrap();
        let machine = temp.path().canonicalize().unwrap().join("machine-state");
        let config = ServiceConfig::new(None, Some(machine.clone())).unwrap();
        let guard = prepare_machine_data(&config).unwrap();
        let source = machine.join("node");
        let node = NativeNetwork::create(&source).await.unwrap();
        let package = ReplacementPackage::new(node.status().node_id, node.anchor);
        let pause = SourcePause {
            package: package.clone(),
            settings: PortableSettings {
                source: SourceRuntime::Native,
                native: Some(serde_json::to_value(ResourceConfig::default()).unwrap()),
                browser: None,
                contact: Default::default(),
                transport: Default::default(),
                path_selection: Default::default(),
                maintenance: Value::Null,
            },
        };
        crate::native_files::write_private_atomic(
            &source.join(SOURCE),
            &serde_json::to_vec(&pause).unwrap(),
        )
        .unwrap();
        let receipt =
            ReplacementReceipt::sign(package, [4; 16], node.store.tips(), &node.node_key).unwrap();
        node.close().await;
        drop(guard);
        assert!(
            fs::read(source.join("node.key"))
                .unwrap()
                .starts_with(b"MCDP")
        );

        use crate::windows_service::config::install_plan::release::{
            NodeRoot, machine_node_root, offline_node_id,
        };
        assert_eq!(machine_node_root(&machine).unwrap(), Some(NodeRoot::Nested));
        assert!(offline_node_id(&machine).unwrap().is_some());
        let archive = temp.path().join("replacement.mio");
        let passphrase = "a local replacement test passphrase";
        NativeClient::retry_node_replacement_backup(&source, &archive, passphrase)
            .await
            .unwrap();
        let (backup, verified) =
            NodeBackup::import_for_restore(&fs::read_to_string(archive).unwrap(), passphrase)
                .unwrap();
        let guard = prepare_machine_data(&config).unwrap();
        let target = machine.join("target");
        let restored = import_native(&backup, verified, &target).await.unwrap();
        assert_eq!(restored.status().node_id, pause.package.identity);
        restored.close().await;
        drop(guard);
        for name in ["node.key", "genesis.credential"] {
            assert!(fs::read(target.join(name)).unwrap().starts_with(b"MCDP"));
        }
        // Exercise the same recursive ACL check as an SCM restart.
        drop(prepare_machine_data(&config).unwrap());

        NativeClient::finalize_node_replacement(&source, &receipt).unwrap();
        assert!(replacement_paused(&source).unwrap());
        assert!(source.join(RETIRED).exists());
        assert_eq!(machine_node_root(&machine).unwrap(), Some(NodeRoot::Nested));
        assert_eq!(offline_node_id(&machine).unwrap(), None);
        // Replay a partial cleanup after the durable retirement receipt.
        crate::native_files::write_private_atomic(
            &source.join("rotation.material.000000000000001a"),
            b"residue",
        )
        .unwrap();
        assert!(!source.join("node.key").exists());
        assert!(NativeClient::finalize_node_replacement(&source, &receipt).unwrap()["already_finalized"]
            .as_bool().unwrap());
        assert!(!source.join("rotation.material.000000000000001a").exists());
        assert!(replacement_paused(&source).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn restore_staging_and_secret_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let parent = tempfile::tempdir().unwrap();
        fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let staging = parent.path().join("staging");
        create_restore_staging(&staging).unwrap();
        let key = staging.join("node.key");
        crate::native_network::write_private(&key, b"test material").unwrap();
        assert_eq!(
            fs::metadata(&staging).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

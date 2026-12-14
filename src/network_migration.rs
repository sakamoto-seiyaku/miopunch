//! One-device, durable prepare → validate → switch → exit lifecycle.
//! The target is deliberately not exposed as a normal NativeNetwork until the
//! switch commits. Its separate store and scoped admission never see source logs.
use crate::{
    admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
    daily_management::{ManagementAction, ManagementError, ManagementSession},
    genesis_recovery::GenesisCredential,
    manual_admission::{AdmissionStage, ManualAdmissionError, ManualExchange, ManualInvitation},
    native_files::{publish_file, sync_directory},
    native_network::{NativeNetwork, NodeError, NodeStatus, write_private},
    offline_replica::{REPLICA_ALPN, ReplicaError, ReplicaOutcome},
    precode::Precode,
};
use iroh::{EndpointAddr, endpoint::Connection};
use p2panda_auth::Access;
use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};

const INVITATION: &str = "migration.invitation";
const TARGET: &str = "migration-target";
const VALIDATED: &str = "migration.validated";
const SWITCHED: &str = "migration.switched";
const EXITED: &str = "migration.exited";
const CANCELLING: &str = "migration.cancelling";
const CANCELLED: &str = "migration.cancelled";
const RESTART: &str = "migration.restart";
pub(crate) const MANAGED: &str = "migration.managed";

pub(crate) fn is_migration_marker(name: &str) -> bool {
    matches!(
        name,
        INVITATION | VALIDATED | SWITCHED | EXITED | CANCELLING | CANCELLED | RESTART | MANAGED
    )
}

pub use crate::migration_progress::MigrationPhase;

pub(crate) fn client_invitation(
    directory: &Path,
) -> Result<Option<crate::client_invitation::ClientInvitation>, NodeError> {
    // A confirmed retry owns the next target even if the process stopped while
    // removing the rejected target or replacing its original invitation.
    let pending = directory.join(RESTART);
    let bytes = match std::fs::read(if pending.exists() {
        pending
    } else {
        directory.join(INVITATION)
    }) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if bytes.len() == 96 {
        // The low-level coordinator stores the fixed-width ManualInvitation.
        return Ok(None);
    }
    Ok(Some(crate::client_invitation::ClientInvitation::decode(
        &bytes,
    )?))
}

pub(crate) fn confirm_client_invitation(
    directory: &Path,
    invitation: &crate::client_invitation::ClientInvitation,
) -> Result<(), NodeError> {
    publish(directory, INVITATION, &invitation.encode()?)
}

/// Commit a contact change without the destructive rejected-application
/// restart marker. The sole destination writer replays this intent on open.
pub(crate) fn renew_client_invitation(
    directory: &Path,
    invitation: &crate::client_invitation::ClientInvitation,
) -> Result<(), NodeError> {
    if target_validated(directory)?
        || committed_switch(directory)?
        || directory.join(RESTART).try_exists()?
    {
        return Err(NodeError::InvalidData);
    }
    crate::native_files::write_private_atomic(&directory.join(INVITATION), &invitation.encode()?)?;
    Ok(())
}

pub(crate) fn restart_client_invitation(
    directory: &Path,
    invitation: &crate::client_invitation::ClientInvitation,
) -> Result<(), NodeError> {
    publish(directory, RESTART, &invitation.encode()?)?;
    recover_client_restart(directory)
}

pub(crate) fn recover_client_restart(directory: &Path) -> Result<(), NodeError> {
    let bytes = match std::fs::read(directory.join(RESTART)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    crate::client_invitation::ClientInvitation::decode(&bytes)?;
    if committed_switch(directory)? {
        return Err(NodeError::InvalidData);
    }
    match std::fs::remove_dir_all(target_directory(directory)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match std::fs::remove_file(directory.join(VALIDATED)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    sync_directory(directory)?;
    // This intent is removed before a new worker can create its target. Recovery
    // can therefore repeat the reset without erasing any new admission result.
    crate::native_files::write_private_atomic(&directory.join(INVITATION), &bytes)?;
    std::fs::remove_file(directory.join(RESTART))?;
    sync_directory(directory)?;
    Ok(())
}

pub(crate) fn target_directory(source: &Path) -> PathBuf {
    source.join(TARGET)
}

/// Inspect the stopped profile while both identities are still intact.
/// Record the returned child in the purge transaction before removing either
/// node. Cleanup replay must use that saved scope, not re-read deleted keys.
pub fn migration_target_for_identity_purge(source: &Path) -> Result<Option<PathBuf>, NodeError> {
    fn regular(path: &Path, directory: bool) -> Result<bool, NodeError> {
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(NodeError::InvalidData);
            }
        }
        if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
            return Err(NodeError::InvalidData);
        }
        Ok(true)
    }

    if !regular(source, true)? {
        return Ok(None);
    }
    let target = target_directory(source);
    if !regular(&target, true)? {
        return if regular(&source.join(SWITCHED), false)? {
            Err(NodeError::InvalidData)
        } else {
            Ok(None)
        };
    }
    if !regular(&target.join(MANAGED), false)? || !marker(&target, MANAGED)? {
        return Err(NodeError::InvalidData);
    }
    for path in [source, &target] {
        for name in ["node.key", "network.anchor", "management.sqlite"] {
            if !regular(&path.join(name), false)? {
                return Err(NodeError::InvalidData);
            }
        }
    }
    let (source_id, source_anchor) = NativeNetwork::saved_identity_binding(source)?;
    let (target_id, target_anchor) = NativeNetwork::saved_identity_binding(&target)?;
    if source_id != target_id || source_anchor == target_anchor {
        return Err(NodeError::InvalidData);
    }
    for name in [INVITATION, RESTART] {
        let invitation = source.join(name);
        if !regular(&invitation, false)? {
            continue;
        }
        let bytes = std::fs::read(invitation)?;
        let material = if name == INVITATION && bytes.len() == 96 {
            bytes.try_into().map_err(|_| NodeError::InvalidData)?
        } else {
            crate::client_invitation::ClientInvitation::decode(&bytes)?.material_bytes()?
        };
        let anchor = ManualInvitation::decode(&material)
            .map_err(|_| NodeError::InvalidData)?
            .anchor;
        if anchor == target_anchor {
            return Ok(Some(target));
        }
    }
    Err(NodeError::InvalidData)
}

pub(crate) fn target_validated(source: &Path) -> Result<bool, NodeError> {
    marker(source, VALIDATED)
}

pub(crate) fn mark_target_validated(source: &Path) -> Result<(), NodeError> {
    publish(source, VALIDATED, b"1")
}

pub(crate) fn committed_switch(source: &Path) -> Result<bool, NodeError> {
    let switched = marker(source, SWITCHED)?;
    if switched && !target_validated(source)? {
        return Err(NodeError::InvalidData);
    }
    Ok(switched)
}

pub(crate) fn mark_switched(source: &Path) -> Result<(), NodeError> {
    publish(source, SWITCHED, b"1")
}

/// Transfer the local choice, never the source network's resource constraints.
pub(crate) fn copy_member_relay_choice(
    source: &NativeNetwork,
    target: &NativeNetwork,
) -> Result<(), NodeError> {
    let disabled = source.resource_configuration()?.member_data_relay_disabled;
    let mut config = target.resource_configuration()?;
    if config.member_data_relay_disabled != disabled {
        config.member_data_relay_disabled = disabled;
        target.save_resource_configuration(&config)?;
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("migration is not at the required stage")]
    Stage,
    #[error("target member data path failed or timed out")]
    Path,
    #[error(transparent)]
    Node(#[from] NodeError),
    #[error(transparent)]
    Admission(#[from] ManualAdmissionError),
    #[error(transparent)]
    Replica(#[from] ReplicaError),
    #[error(transparent)]
    Management(#[from] ManagementError),
}

/// Owns both contexts and exposes exactly one for normal operations. Like the
/// existing native entry, the caller must own the directory exclusively; open
/// it through this entry on restart, never as two concurrent native processes.
pub struct NetworkMigration {
    source: NativeNetwork,
    target: NativeNetwork,
    directory: PathBuf,
    switched: bool,
    switch_unknown: bool,
    exited: bool,
    validated: bool,
    cancelling: bool,
    cancelled: bool,
}

impl NetworkMigration {
    /// This explicit call is this device's confirmation. No other device or
    /// source member is changed. The invitation contains no admission secret.
    pub async fn prepare(
        source: NativeNetwork,
        invitation: ManualInvitation,
    ) -> Result<Self, MigrationError> {
        if source.anchor == invitation.anchor
            || source.directory.join(INVITATION).exists()
            || !source
                .status()
                .members
                .iter()
                .any(|(id, _)| *id == source.status().node_id)
        {
            return Err(MigrationError::Stage);
        }
        let directory = source.directory.clone();
        publish(&directory, INVITATION, &invitation.encode())?;
        Self::load(source, directory).await
    }

    pub async fn open(directory: impl AsRef<Path>) -> Result<Self, MigrationError> {
        let directory = directory.as_ref().to_path_buf();
        let source = NativeNetwork::open_migration_context(&directory).await?;
        Self::load(source, directory).await
    }

    async fn load(source: NativeNetwork, directory: PathBuf) -> Result<Self, MigrationError> {
        let bytes = std::fs::read(directory.join(INVITATION)).map_err(NodeError::from)?;
        let invitation =
            ManualInvitation::decode(&bytes.try_into().map_err(|_| NodeError::InvalidData)?)?;
        if invitation.anchor == source.anchor {
            return Err(MigrationError::Stage);
        }
        let path = target_directory(&directory);
        let target = if path.exists() {
            NativeNetwork::open_migration_context(&path).await?
        } else {
            NativeNetwork::join_migration(&path, invitation, &source.node_key).await?
        };
        if target.anchor != invitation.anchor || target.status().node_id != source.status().node_id
        {
            return Err(NodeError::InvalidData.into());
        }
        if !path.join("resources.json").exists() {
            target.save_resource_configuration(&source.resource_configuration()?)?;
        }
        let switched = marker(&directory, SWITCHED)?;
        let cancelling = marker(&directory, CANCELLING)?;
        let cancelled = marker(&directory, CANCELLED)?;
        if (switched && cancelling)
            || (cancelled && !cancelling)
            || (cancelled
                && target
                    .status()
                    .members
                    .iter()
                    .any(|(id, _)| *id == target.status().node_id))
        {
            return Err(MigrationError::Stage);
        }
        let exited = marker(&directory, EXITED)?;
        let validated = marker(&directory, VALIDATED)?;
        // A lost/rolled-back progress marker cannot override signed departure.
        // Ambiguous state fails closed instead of reopening source membership.
        let source_member = source
            .status()
            .members
            .iter()
            .any(|(id, _)| *id == source.status().node_id);
        if (!source_member || exited) && !switched {
            return Err(MigrationError::Stage);
        }
        if switched && !validated {
            return Err(MigrationError::Stage);
        }
        if exited && source_member {
            return Err(MigrationError::Stage);
        }
        target
            .gate
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
        let result = Self {
            source,
            target,
            directory,
            switched,
            switch_unknown: false,
            exited,
            validated,
            cancelling,
            cancelled,
        };
        result.apply_restrictions();
        Ok(result)
    }

    fn apply_restrictions(&self) {
        if self.switch_unknown {
            self.source.gate.restrict_lifecycle(Some(BTreeSet::new()));
            self.target.gate.restrict_lifecycle(Some(BTreeSet::new()));
        } else if self.switched {
            self.source.gate.restrict_lifecycle(Some(BTreeSet::new()));
            self.target.gate.restrict_lifecycle(None);
        } else if self.cancelling {
            self.target.gate.restrict_lifecycle(Some(BTreeSet::new()));
        } else {
            self.target.gate.restrict_lifecycle(Some(BTreeSet::from([
                ADMISSION_REQUEST_ALPN.to_vec(),
                REPLICA_ALPN.to_vec(),
            ])));
        }
    }

    #[cfg(feature = "replica-test-hooks")]
    pub fn set_checkpoint_observer(
        &mut self,
        observer: fn(crate::management_store::RecordCheckpoint),
    ) {
        self.source.store.set_checkpoint_observer(observer);
        self.target.store.set_checkpoint_observer(observer);
    }

    pub fn phase(&self) -> MigrationPhase {
        if self.cancelled {
            MigrationPhase::Cancelled
        } else if self.cancelling {
            MigrationPhase::Cancelling
        } else if self.exited {
            MigrationPhase::SourceExited
        } else if self.switched {
            MigrationPhase::Switched
        } else if self.validated {
            MigrationPhase::Validated
        } else {
            match self.target.admission_stage() {
                AdmissionStage::Complete => MigrationPhase::MaterialsSaved,
                AdmissionStage::PendingMaterials => MigrationPhase::PendingMaterials,
                _ => MigrationPhase::Preparing,
            }
        }
    }
    pub fn active(&self) -> &NativeNetwork {
        if self.switched {
            &self.target
        } else {
            &self.source
        }
    }
    pub fn active_mut(&mut self) -> &mut NativeNetwork {
        if self.switched {
            &mut self.target
        } else {
            &mut self.source
        }
    }
    pub fn configure_target_resources(
        &self,
        config: &crate::resources::ResourceConfig,
    ) -> Result<(), MigrationError> {
        self.preparing()?;
        self.target.save_resource_configuration(config)?;
        Ok(())
    }
    pub fn target_status(&self) -> NodeStatus {
        self.target.status()
    }
    pub fn source_status(&self) -> NodeStatus {
        self.source.status()
    }

    fn preparing(&self) -> Result<(), MigrationError> {
        if self.switched || self.switch_unknown || self.cancelling {
            Err(MigrationError::Stage)
        } else {
            Ok(())
        }
    }

    /// Resume the same durable request and original result. New-contact completion
    /// explicitly changes only the target binding and uses the new code's quota.
    pub async fn use_new_target_precode(&mut self, code: &Precode) -> Result<(), MigrationError> {
        self.preparing()?;
        self.target.begin_precode_completion(code).await?;
        Ok(())
    }

    pub async fn redeem_target(
        &mut self,
        address: EndpointAddr,
        code: &Precode,
    ) -> Result<AdmissionStage, MigrationError> {
        self.deliver_target(address, Some(code)).await
    }
    pub async fn request_target(
        &mut self,
        address: EndpointAddr,
    ) -> Result<AdmissionStage, MigrationError> {
        self.deliver_target(address, None).await
    }
    async fn deliver_target(
        &mut self,
        address: EndpointAddr,
        code: Option<&Precode>,
    ) -> Result<AdmissionStage, MigrationError> {
        self.preparing()?;
        let endpoint = self
            .target
            .bind_configured_endpoint(Ipv4Addr::UNSPECIFIED)
            .await?;
        let result = async {
            let connection = tokio::time::timeout(
                Duration::from_secs(15),
                endpoint.connect_control(address, ADMISSION_REQUEST_ALPN),
            )
            .await
            .map_err(|_| MigrationError::Path)?
            .map_err(|_| MigrationError::Path)?;
            let exchange = if let Some(code) = code {
                self.target
                    .request_precode_admission(&connection, code)
                    .await?
            } else {
                self.target.request_manual_admission(&connection).await?
            };
            if let ManualExchange::Materials(delivery) = exchange {
                self.target.complete_manual_admission(delivery).await?;
            }
            Ok(self.target.admission_stage())
        }
        .await;
        endpoint.close().await;
        result
    }

    /// Real authenticated member LogSync exchanges application data. Restricted
    /// control handshakes and invitation delivery cannot set this durable fact.
    pub async fn validate_target(
        &mut self,
        address: EndpointAddr,
    ) -> Result<ReplicaOutcome, MigrationError> {
        self.preparing()?;
        if self.target.admission_stage() != AdmissionStage::Complete {
            return Err(MigrationError::Stage);
        }
        let endpoint = self
            .target
            .bind_configured_endpoint(Ipv4Addr::UNSPECIFIED)
            .await?;
        let result = async {
            let connection: Connection = tokio::time::timeout(
                Duration::from_secs(15),
                endpoint.connect(address, REPLICA_ALPN),
            )
            .await
            .map_err(|_| MigrationError::Path)?
            .map_err(|_| MigrationError::Path)?;
            let outcome = self.target.sync_replica(&connection).await?;
            if !outcome.complete() || !self.target.gate.allows(&connection, ProtocolScope::Member) {
                return Err(MigrationError::Path);
            }
            mark_target_validated(&self.directory)?;
            #[cfg(feature = "replica-test-hooks")]
            self.source
                .store
                .observe(crate::management_store::RecordCheckpoint::MigrationValidated);
            self.validated = true;
            Ok(outcome)
        }
        .await;
        endpoint.close().await;
        result
    }

    pub fn begin_source_management_session(&self) -> ManagementSession {
        self.source.begin_management_session()
    }
    pub fn confirm_source_exit(
        &self,
        session: &mut ManagementSession,
        credential: GenesisCredential,
        timeout: Duration,
    ) -> Result<(), MigrationError> {
        self.source.confirm_genesis_action(
            session,
            credential,
            ManagementAction::RemoveMember(self.source.status().node_id),
            timeout,
        )?;
        Ok(())
    }
    pub async fn switch(&mut self, session: &mut ManagementSession) -> Result<(), MigrationError> {
        self.source.check_management_session(session)?;
        if self.switch_unknown {
            match marker(&self.directory, SWITCHED)? {
                true => {
                    self.switch_unknown = false;
                    self.switched = true;
                    self.apply_restrictions();
                    return Ok(());
                }
                false => {
                    self.switch_unknown = false;
                    self.source.gate.restrict_lifecycle(None);
                    self.apply_restrictions();
                }
            }
        }
        if self.switched {
            return Ok(());
        }
        if self.cancelling
            || !self.validated
            || self.target.admission_stage() != AdmissionStage::Complete
        {
            return Err(MigrationError::Stage);
        }
        copy_member_relay_choice(&self.source, &self.target)?;
        let published = mark_switched(&self.directory);
        // Publication may succeed before directory flushing reports an error.
        // Honor a possibly committed switch in this process too; never keep
        // serving the source while restart would select the destination.
        if let Err(error) = published {
            match marker(&self.directory, SWITCHED) {
                Ok(true) => self.switched = true,
                Ok(false) => {}
                Err(read_error) => {
                    self.switch_unknown = true;
                    self.apply_restrictions();
                    return Err(read_error.into());
                }
            }
            self.apply_restrictions();
            return Err(error.into());
        }
        #[cfg(feature = "replica-test-hooks")]
        self.source
            .store
            .observe(crate::management_store::RecordCheckpoint::MigrationSwitched);
        self.switched = true;
        self.apply_restrictions();
        Ok(())
    }
    /// Separately durable source departure. After restart, an administrator
    /// confirms the departure again; target remains active while exit is pending.
    pub async fn finish_source_exit(
        &mut self,
        session: &mut ManagementSession,
    ) -> Result<(), MigrationError> {
        if !self.switched {
            return Err(MigrationError::Stage);
        }
        if self.exited {
            return Ok(());
        }
        let id = self.source.status().node_id;
        if self
            .source
            .status()
            .members
            .iter()
            .any(|(member, _)| *member == id)
        {
            self.source
                .manage(session, ManagementAction::RemoveMember(id))
                .await?;
        }
        #[cfg(feature = "replica-test-hooks")]
        self.source
            .store
            .observe(crate::management_store::RecordCheckpoint::MigrationSourceExitCommitted);
        publish(&self.directory, EXITED, b"1")?;
        self.exited = true;
        Ok(())
    }
    /// Explicitly leave the prepared destination and retain its signed departure
    /// for forwarding. Unknown approval must first resume delivery; closing the
    /// coordinator merely pauses. An independently appointed target admin needs
    /// that target's genesis credential, never the source credential.
    pub async fn cancel_preparation(
        &mut self,
        credential: Option<GenesisCredential>,
    ) -> Result<(), MigrationError> {
        if self.switched || self.switch_unknown {
            return Err(MigrationError::Stage);
        }
        if self.cancelled {
            return Ok(());
        }
        let id = self.target.status().node_id;
        let member = self
            .target
            .status()
            .members
            .iter()
            .any(|(member, _)| *member == id);
        if !member && !self.cancelling {
            return Err(MigrationError::Stage);
        }
        let mut session = self.target.begin_management_session();
        if let Some(credential) = credential {
            self.target.confirm_genesis_action(
                &mut session,
                credential,
                ManagementAction::RemoveMember(id),
                Duration::from_secs(60),
            )?;
        }
        if member
            && self
                .target
                .status()
                .members
                .contains(&(id, Access::manage()))
            && !self
                .target
                .management_confirmation_matches(&session, ManagementAction::RemoveMember(id))
        {
            return Err(ManagementError::ElevationRequired.into());
        }
        publish(&self.directory, CANCELLING, b"1")?;
        self.cancelling = true;
        self.apply_restrictions();
        if member {
            self.target
                .manage(&mut session, ManagementAction::RemoveMember(id))
                .await?;
        }
        publish(&self.directory, CANCELLED, b"1")?;
        self.cancelled = true;
        Ok(())
    }

    pub async fn cancelled_target_history(
        &self,
    ) -> Result<Vec<crate::management_store::ManagementRecord>, MigrationError> {
        if !self.cancelled {
            return Err(MigrationError::Stage);
        }
        self.target
            .management_history()
            .await
            .map_err(NodeError::from)
            .map_err(Into::into)
    }

    /// Signed departure is retained for offline forwarding, without restoring
    /// source business or requiring a global cross-network transaction.
    pub async fn source_history(
        &self,
    ) -> Result<Vec<crate::management_store::ManagementRecord>, MigrationError> {
        self.source
            .management_history()
            .await
            .map_err(NodeError::from)
            .map_err(Into::into)
    }
    pub async fn close(self) {
        self.target.close().await;
        self.source.close().await;
    }
}

fn marker(directory: &Path, name: &str) -> Result<bool, NodeError> {
    match std::fs::read(directory.join(name)) {
        Ok(bytes) if bytes == b"1" => Ok(true),
        Ok(_) => Err(NodeError::InvalidData),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
fn publish(directory: &Path, name: &str, bytes: &[u8]) -> Result<(), NodeError> {
    let target = directory.join(name);
    if target.exists() {
        return if std::fs::read(target)? == bytes {
            Ok(())
        } else {
            Err(NodeError::InvalidData)
        };
    }
    let temporary = directory.join(format!(".migration-{:032x}", rand::random::<u128>()));
    write_private(&temporary, bytes)?;
    let result = publish_file(&temporary, &target);
    let _ = std::fs::remove_file(&temporary);
    result?;
    sync_directory(directory)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_marker_distinguishes_absence_commit_and_read_errors() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SWITCHED);
        assert!(!marker(directory.path(), SWITCHED).unwrap());
        std::fs::write(&path, b"1").unwrap();
        assert!(marker(directory.path(), SWITCHED).unwrap());
        std::fs::write(&path, b"invalid").unwrap();
        assert!(matches!(
            marker(directory.path(), SWITCHED),
            Err(NodeError::InvalidData)
        ));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            marker(directory.path(), SWITCHED),
            Err(NodeError::Io(_))
        ));
    }
    #[tokio::test]
    async fn purge_scope_rejects_an_unrelated_node_at_the_managed_path() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("node");
        let source = NativeNetwork::create(&profile).await.unwrap();
        assert!(
            migration_target_for_identity_purge(&profile)
                .unwrap()
                .is_none()
        );
        let child = target_directory(&profile);
        let unrelated = NativeNetwork::create(&child).await.unwrap();
        let invitation = unrelated.manual_invitation().unwrap().encode();
        publish(&profile, INVITATION, &invitation).unwrap();
        write_private(&child.join(MANAGED), b"1").unwrap();
        source.close().await;
        unrelated.close().await;
        assert!(matches!(
            migration_target_for_identity_purge(&profile),
            Err(NodeError::InvalidData)
        ));
        assert!(child.join("node.key").is_file());
    }
}

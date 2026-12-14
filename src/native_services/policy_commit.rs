//! The only replacement of services.records. Management has its own commit
//! boundary; a staged service edit must revalidate that view before publication.
use super::{
    ClientError, NativeFiles, NativeNetwork, NativeServices, PolicyCommits, Service, ServiceAccess,
    ServiceAction,
};
use crate::{native_files::PrivateReplacement, virtual_network::LocalSettings};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

/// An authoritative local setting is saved. Retrying the runtime operation
/// must not undo the setting or assume that access was left unchanged.
#[derive(Debug, thiserror::Error)]
#[error("{context}: {source}")]
pub struct ApplyPending {
    pub(crate) context: &'static str,
    #[source]
    pub(crate) source: ClientError,
}

/// Only records cross the wire. A stopped-node backup copies this whole file;
/// portable node replacements supply just the signed originals.
#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct PolicyImage {
    pub(super) records: Vec<Vec<u8>>,
    local: LocalPolicy,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
struct LocalPolicy {
    // Linux opt-in and its canonical path are local, never signed or sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linux_receiver: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linux_receive_folder: Option<crate::native_files::FileReceiveFolder>,
    desktop_input: Option<bool>,
    // Machine-wide master only. Consent and filters belong to the current
    // private bridge; they cannot be restored from this image.
    #[serde(default)]
    notifications: bool,
    virtual_network: Option<LocalSettings>,
}

impl PolicyImage {
    pub(super) fn read(path: &Path) -> Result<Self, ClientError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        if bytes.trim_ascii_start().starts_with(b"[") {
            return Ok(Self {
                records: serde_json::from_slice(&bytes)?,
                local: LocalPolicy::default(),
            });
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn encode(&self) -> Result<Vec<u8>, ClientError> {
        // Keep the signed-only form shared with import and offline ledger readers.
        if self.local == LocalPolicy::default() {
            Ok(serde_json::to_vec(&self.records)?)
        } else {
            Ok(serde_json::to_vec(self)?)
        }
    }
}

impl NativeServices {
    pub(crate) fn loaded_notification_switch(&self) -> bool {
        self.image.local.notifications
    }

    pub(crate) fn loaded_virtual_network_settings(&self) -> LocalSettings {
        self.image.local.virtual_network.clone().unwrap_or_default()
    }

    pub(crate) fn loaded_desktop_input_switch(&self) -> Option<bool> {
        self.image.local.desktop_input
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn restore_linux_receiver(
        &self,
        node: &NativeNetwork,
        files: &NativeFiles,
    ) -> Result<(), ClientError> {
        use std::os::unix::ffi::OsStrExt;

        // The saved binding is the opt-in; explicit disable clears it.
        // A previous declaration can be inactive because the folder was unavailable.
        let Some(bytes) = &self.image.local.linux_receiver else {
            return Ok(());
        };
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
        let access = self.access_shared(node)?;
        if self.guest.is_some()
            || files.external_receive_enabled().is_some()
            || !access.member(access.local)
        {
            return Ok(());
        }
        files.restore_linux_receiver(path).await?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn loaded_linux_receive_preference(&self) -> crate::native_files::FileReceiveFolder {
        self.image
            .local
            .linux_receive_folder
            .clone()
            .unwrap_or_default()
    }

    /// Carry the profile's default, not the source network's receive opt-in.
    /// Only used before the migration target has a policy writer.
    #[cfg(target_os = "linux")]
    pub(crate) fn copy_linux_receive_folder(
        source: &Path,
        target: &Path,
    ) -> Result<(), ClientError> {
        let preference = PolicyImage::read(&source.join("services.records"))?
            .local
            .linux_receive_folder;
        let path = target.join("services.records");
        let mut image = PolicyImage::read(&path)?;
        if image.local.linux_receive_folder != preference {
            image.local.linux_receive_folder = preference;
            crate::native_files::write_private_atomic(&path, &image.encode()?)?;
        }
        Ok(())
    }

    pub(super) fn require_verified_policy(&self) -> Result<(), ClientError> {
        if self.policy_unverified {
            return Err("unconfirmed policy replacement; reopen the node before editing".into());
        }
        Ok(())
    }

    pub(crate) fn desktop_input_switch(directory: &Path) -> Result<Option<bool>, ClientError> {
        Ok(PolicyImage::read(&directory.join("services.records"))?
            .local
            .desktop_input)
    }

    pub(crate) fn virtual_network_settings(directory: &Path) -> Result<LocalSettings, ClientError> {
        Ok(PolicyImage::read(&directory.join("services.records"))?
            .local
            .virtual_network
            .unwrap_or_default())
    }
}

/// Desktop input takes its non-Send host guard only after staging. VN
/// captures intent, never the packet guard, and reacquires it at install.
pub(crate) enum LocalPolicyEdit<'a> {
    DesktopInput(Box<dyn FnOnce() + 'a>),
    VirtualNetwork(LocalSettings, Box<dyn FnOnce() + Send + 'a>),
}

pub(super) type NetworkEdit<'a> = (LocalSettings, Box<dyn FnOnce() + Send + 'a>);

impl<'a> LocalPolicyEdit<'a> {
    pub(crate) fn desktop_input(_enabled: bool, apply: impl FnOnce() + 'a) -> Self {
        Self::DesktopInput(Box::new(apply))
    }

    pub(crate) fn virtual_network(
        settings: LocalSettings,
        apply: impl FnOnce() + Send + 'a,
    ) -> Self {
        Self::VirtualNetwork(settings, Box::new(apply))
    }

    pub(super) fn network(self) -> Result<NetworkEdit<'a>, ClientError> {
        match self {
            Self::VirtualNetwork(settings, apply) => Ok((settings, apply)),
            Self::DesktopInput(_) => Err("expected virtual network settings".into()),
        }
    }

    fn installer(self) -> Box<dyn FnOnce() + 'a> {
        match self {
            Self::DesktopInput(apply) => apply,
            Self::VirtualNetwork(_, apply) => apply,
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) enum CommitFault {
    #[default]
    None,
    BeforeWrite,
    LostReply,
    Unreadable,
    DirectorySync,
    BeforePublish,
    Staged(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>),
}

#[cfg(feature = "miocube-test-hooks")]
impl crate::native_client::NativeClient {
    /// Interrupt a local edit after flushing, without disrupting background sync.
    #[doc(hidden)]
    pub async fn test_fail_next_local_policy_replace(&self) {
        self.runtime().services.lock().await.fail_next_local_replace = true;
    }
}

pub(super) struct PolicyCommit {
    path: PathBuf,
    image: PolicyImage,
    base: Arc<PolicyImage>,
    storage: Arc<crate::native_files::PrivateFileOwner>,
    access: Option<ServiceAccess>,
    #[cfg(test)]
    fault: CommitFault,
}

struct StagedPolicy {
    commit: PolicyCommit,
    file: PrivateReplacement,
}

impl PolicyCommit {
    fn prepare(
        services: &mut NativeServices,
        access: Option<ServiceAccess>,
    ) -> Result<Self, ClientError> {
        services.require_verified_policy()?;
        Ok(Self {
            path: services.path.clone(),
            base: services.image.clone(),
            storage: services.storage.clone(),
            image: PolicyImage {
                records: Vec::new(),
                local: services.image.local.clone(),
            },
            access,
            #[cfg(test)]
            fault: std::mem::take(&mut services.fault),
        })
    }

    pub(super) async fn save_locked(
        services: &mut NativeServices,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        access: ServiceAccess,
    ) -> Result<(), ClientError> {
        let staged = Self::prepare(services, Some(access))?.stage_async().await?;
        staged.publish(services, node, files, None, || ()).map(drop)
    }

    async fn stage_async(self) -> Result<StagedPolicy, ClientError> {
        let storage = self.storage.clone();
        let staged = storage.run(move || self.stage()).await??;
        #[cfg(test)]
        staged.pause_if_requested().await;
        Ok(staged)
    }

    fn stage(mut self) -> Result<StagedPolicy, ClientError> {
        #[cfg(test)]
        if matches!(self.fault, CommitFault::BeforeWrite) {
            return Err(io::Error::other("policy write interrupted").into());
        }
        if let Some(access) = &self.access {
            self.image.records = access.ledger.records().to_vec();
        } else {
            self.image.records = self.base.records.clone();
        }
        let file = PrivateReplacement::stage(&self.path, &self.image.encode()?)?;
        Ok(StagedPolicy { commit: self, file })
    }
}

impl StagedPolicy {
    #[cfg(test)]
    async fn pause_if_requested(&self) {
        if let CommitFault::Staged(ready, resume) = &self.commit.fault {
            ready.notify_one();
            resume.notified().await;
        }
    }

    /// No await or fallible host work between the decision and publication.
    /// A failed rename may have lost its reply; accept only an exact readback
    /// of the complete candidate, never the presence of a signed head alone.
    fn publish<R>(
        self,
        services: &mut NativeServices,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        install_local: Option<Box<dyn FnOnce() + '_>>,
        after_access: impl FnOnce() -> R,
    ) -> Result<(R, DirectorySync), ClientError> {
        services.require_verified_policy()?;
        #[cfg(feature = "miocube-test-hooks")]
        if install_local.is_some() && std::mem::take(&mut services.fail_next_local_replace) {
            return Err(io::Error::other("policy replacement interrupted").into());
        }
        let Self { commit, file } = self;
        if !Arc::ptr_eq(&services.image, &commit.base) {
            return Err("local policy changed during preparation".into());
        }
        if services.path != commit.path {
            return Err("policy location changed during preparation".into());
        }
        let replaced = file.replace();
        #[cfg(test)]
        let replaced = replaced.and_then(|()| match &commit.fault {
            CommitFault::LostReply | CommitFault::Unreadable => {
                Err(io::Error::other("lost replacement reply"))
            }
            _ => Ok(()),
        });
        if let Err(error) = replaced {
            let readback = PolicyImage::read(&commit.path);
            #[cfg(test)]
            let readback = match &commit.fault {
                CommitFault::Unreadable => Err(io::Error::other("readback unavailable").into()),
                _ => readback,
            };
            match readback {
                Ok(saved) if saved == commit.image => {}
                Ok(saved) if saved == *services.image => return Err(error.into()),
                _ => {
                    // Neither revision could be established. Do not overwrite
                    // a possibly committed revocation with a stale candidate.
                    services.policy_unverified = true;
                    return Err(format!(
                        "policy replacement unconfirmed; reopen the node: {error}"
                    )
                    .into());
                }
            }
        }

        #[cfg(test)]
        if matches!(commit.fault, CommitFault::BeforePublish) {
            panic!("interrupted after policy replacement");
        }
        services.image = Arc::new(commit.image);
        // Release the host fence before enforcing access on the same host.
        if let Some(install_local) = install_local {
            install_local();
        }
        if let Some(access) = commit.access {
            let access = Arc::new(access);
            *services.access_projection.get_mut().unwrap() = Some(super::AccessProjection {
                anchor: node.anchor,
                local: access.local,
                access: access.clone(),
            });
            PolicyCommits::publish_access(services, node, files, access);
        }
        let result = after_access();
        Ok((
            result,
            DirectorySync {
                storage: commit.storage,
                files: files.clone(),
                path: node.directory.clone(),
                #[cfg(test)]
                fail: matches!(commit.fault, CommitFault::DirectorySync),
            },
        ))
    }
}

// Rename already decided the revision. Flush after releasing both guards,
// including on an early return; a durability warning cannot undo publication.
struct DirectorySync {
    storage: Arc<crate::native_files::PrivateFileOwner>,
    files: Arc<NativeFiles>,
    path: PathBuf,
    #[cfg(test)]
    fail: bool,
}

impl Drop for DirectorySync {
    fn drop(&mut self) {
        let path = self.path.clone();
        #[cfg(test)]
        let fail = self.fail;
        let storage = self.storage.clone();
        self.files.track_job(tokio::spawn(async move {
            let synced = storage
                .run(move || crate::native_files::sync_directory(&path))
                .await
                .and_then(|result| result);
            #[cfg(test)]
            let synced = if fail {
                Err(io::Error::other("directory sync failed"))
            } else {
                synced
            };
            if let Err(error) = synced {
                tracing::warn!(%error, "policy committed; directory sync failed");
            }
        }));
    }
}

#[derive(Clone, Copy)]
pub(super) enum FileDeclaration {
    Enable(u64),
    Disable,
    Closed,
    External,
    RefreshStale,
}

/// A short view inside a writer reservation. Consume the view before waiting
/// for I/O; no borrowed ledger or host guard can cross that boundary.
pub(super) struct PolicyWrite<'a> {
    pub(super) policy: &'a PolicyCommits,
    pub(super) node: tokio::sync::MutexGuard<'a, NativeNetwork>,
    pub(super) services: tokio::sync::MutexGuard<'a, NativeServices>,
    // Fields drop in declaration order, after node and services.
    sync: Option<DirectorySync>,
}

impl<'a> PolicyWrite<'a> {
    pub(super) async fn lock(policy: &'a PolicyCommits) -> Self {
        Self {
            policy,
            node: policy.node.lock().await,
            services: policy.services.lock().await,
            sync: None,
        }
    }

    pub(super) fn access(&self) -> Result<Arc<ServiceAccess>, ClientError> {
        self.services.access_shared(&self.node)
    }

    pub(super) fn require_current(&self, base: &Arc<ServiceAccess>) -> Result<(), ClientError> {
        self.services.require_verified_policy()?;
        if !Arc::ptr_eq(base, &self.access()?) {
            return Err("membership or policy changed during preparation".into());
        }
        Ok(())
    }

    async fn stage(
        mut self,
        next: Option<ServiceAccess>,
        input: Option<bool>,
        receiver: Option<Option<Vec<u8>>>,
    ) -> Result<(Self, StagedPolicy), ClientError> {
        let base = self.access()?;
        let mut commit = PolicyCommit::prepare(&mut self.services, next)?;
        if let Some(receiver) = receiver {
            commit.image.local.linux_receiver = receiver;
        }
        if let Some(enabled) = input {
            commit.image.local.desktop_input = Some(enabled);
        }
        let policy = self.policy;
        drop(self);
        let staged = commit.stage_async().await?;
        let tx = Self::lock(policy).await;
        tx.require_current(&base)?;
        Ok((tx, staged))
    }

    fn publish(
        &mut self,
        staged: StagedPolicy,
        local: Option<LocalPolicyEdit<'_>>,
    ) -> Result<(), ClientError> {
        let ((), sync) = staged.publish(
            &mut self.services,
            &self.node,
            &self.policy.files,
            local.map(LocalPolicyEdit::installer),
            || (),
        )?;
        self.sync = Some(sync);
        Ok(())
    }

    pub(super) async fn save(self, next: ServiceAccess) -> Result<Self, ClientError> {
        self.save_checked(next, |_| Ok(())).await
    }

    pub(super) async fn save_checked(
        self,
        next: ServiceAccess,
        check: impl FnOnce(&Self) -> Result<(), ClientError>,
    ) -> Result<Self, ClientError> {
        let (mut tx, staged) = self.stage(Some(next), None, None).await?;
        check(&tx)?;
        tx.publish(staged, None)?;
        Ok(tx)
    }

    pub(super) async fn save_input(
        self,
        next: Option<ServiceAccess>,
        input: &crate::native_desktop_input::NativeDesktopInput,
        enabled: Option<bool>,
        capability: (bool, bool),
    ) -> Result<Self, ClientError> {
        if enabled.is_none() && next.is_none() {
            return Ok(self);
        }
        let (mut tx, staged) = self.stage(next, enabled, None).await?;
        if enabled.is_none() && input.capability() != capability {
            return Err("desktop input capability changed during preparation".into());
        }
        // Take the host fence only for the final synchronous decision.
        let switch = enabled
            .map(|enabled| input.prepare_switch(enabled))
            .transpose()?;
        tx.publish(staged, switch)?;
        Ok(tx)
    }

    pub(super) async fn save_network(
        mut self,
        next: Option<ServiceAccess>,
        (settings, apply): NetworkEdit<'_>,
        check: impl FnOnce(&Self) -> Result<(), ClientError>,
    ) -> Result<Self, ClientError> {
        let base = self.access()?;
        let mut commit = PolicyCommit::prepare(&mut self.services, next)?;
        commit.image.local.virtual_network = Some(settings);
        let policy = self.policy;
        drop(self);
        let staged = commit.stage_async().await?;
        let mut tx = Self::lock(policy).await;
        tx.require_current(&base)?;
        check(&tx)?;
        let ((), sync) = staged.publish(
            &mut tx.services,
            &tx.node,
            &policy.files,
            Some(apply),
            || (),
        )?;
        tx.sync = Some(sync);
        Ok(tx)
    }

    pub(super) async fn declare_files(self, edit: FileDeclaration) -> Result<Self, ClientError> {
        let policy = self.policy;
        let files = &policy.files;
        let generation = match edit {
            FileDeclaration::Enable(generation) => generation,
            _ => policy.receiver.lock().unwrap().generation,
        };
        let external = files.external_receive_enabled();
        let enabled = match edit {
            FileDeclaration::Enable(_) => true,
            // A drain can overlap a newer enable. Never sign it away.
            FileDeclaration::Disable if files.configured_enabled() => {
                self.services.notify_service_sync();
                return Ok(self);
            }
            FileDeclaration::Disable | FileDeclaration::Closed => false,
            FileDeclaration::External => match external {
                Some(active) => active,
                None => return Ok(self),
            },
            FileDeclaration::RefreshStale => files.enabled(),
        };
        let directory = if external == Some(true) {
            files.receive_directory()?
        } else {
            None
        };
        let check = |tx: &Self| -> Result<(), ClientError> {
            if files.external_receive_enabled() != external
                || (directory.is_some() && files.receive_directory()? != directory)
                || (enabled && (!files.configured_enabled() || external == Some(false)))
            {
                return Err("file receiver changed during preparation".into());
            }
            if matches!(edit, FileDeclaration::Enable(_)) {
                tx.services.require_file_access(&tx.node)?;
            }
            Ok(())
        };
        if policy.receiver.lock().unwrap().generation != generation {
            return Err("file receiver superseded during preparation".into());
        }
        check(&self)?;
        let next = if matches!(edit, FileDeclaration::RefreshStale) {
            let access = self.access()?;
            let Some(change) = access.refresh_declaration(Service::Files, true, enabled) else {
                return Ok(self);
            };
            let mut next = PolicyCommits::prepare_action(&self.node, &access, change)?;
            next.add_provider_receipts(&self.node.node_key)?;
            Some(next)
        } else {
            PolicyCommits::prepare_declaration(
                &self.services,
                &self.node,
                Service::Files,
                true,
                enabled,
            )?
        };
        let receiver = if cfg!(target_os = "linux") && external.is_none() {
            match edit {
                FileDeclaration::Enable(_) => Some(
                    files
                        .receive_directory()?
                        .map(|path| path.as_os_str().as_encoded_bytes().to_vec()),
                ),
                FileDeclaration::Disable | FileDeclaration::Closed => Some(None),
                _ => None,
            }
        } else {
            None
        };
        let receiver = receiver.filter(|value| value != &self.services.image.local.linux_receiver);
        let (mut tx, staged) = if next.is_some() || receiver.is_some() {
            let (tx, staged) = self.stage(next, None, receiver).await?;
            (tx, Some(staged))
        } else {
            (self, None)
        };
        let current = policy.receiver.lock().unwrap();
        if current.generation != generation {
            return Err("file receiver superseded during preparation".into());
        }
        check(&tx)?;
        if let Some(staged) = staged {
            tx.publish(staged, None)?;
            tx.services.notify_service_sync();
        } else if matches!(edit, FileDeclaration::Enable(_) | FileDeclaration::Disable) {
            tx.services.notify_service_sync();
        }
        Ok(tx)
    }
}

impl PolicyCommits {
    /// Persist the provider switch independently of any user's preferences.
    pub(super) async fn commit_notifications(
        &self,
        notifications: &super::NotificationRuntime,
        enabled: bool,
    ) -> Result<(), ClientError> {
        // A disable fences even a concurrent enable still flushing its image.
        let intent = notifications.begin_switch(enabled);
        let _writer = self.writer.lock().await;
        let mut tx = PolicyWrite::lock(self).await;
        let base = tx.access()?;
        if tx.services.guest.is_some() || !base.member(base.local) {
            return Err("notification sharing requires membership".into());
        }
        let (capable, _) = notifications.declaration();
        // This declaration advertises availability, not permission to open
        // a subscription. Keep the master even when the bridge is absent.
        let next = Self::prepare_declaration(
            &tx.services,
            &tx.node,
            Service::Notifications,
            capable,
            capable && enabled,
        )?;
        let mut commit = PolicyCommit::prepare(&mut tx.services, next)?;
        commit.image.local.notifications = enabled;
        drop(tx);
        let staged = commit.stage_async().await?;
        let mut tx = PolicyWrite::lock(self).await;
        tx.require_current(&base)?;
        let install = notifications.prepare_switch(intent, enabled, capable)?;
        let ((), sync) = staged.publish(
            &mut tx.services,
            &tx.node,
            &self.files,
            Some(Box::new(install)),
            || (),
        )?;
        tx.sync = Some(sync);
        tx.services.notify_service_sync();
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_linux_receive_preference(
        mut self,
        folder: crate::native_files::FileReceiveFolder,
    ) -> Self {
        self.receiver.get_mut().unwrap().preference = folder;
        self
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_receive_folder(
        &self,
    ) -> Result<(crate::native_files::FileReceiveFolder, Option<PathBuf>), ClientError> {
        // The committed preference and binding are installed under one fence.
        let current = self.receiver.lock().unwrap();
        Ok((current.preference.clone(), self.files.receive_directory()?))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_receive_preference(&self) -> crate::native_files::FileReceiveFolder {
        self.receiver.lock().unwrap().preference.clone()
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn set_linux_receive_folder(
        &self,
        folder: crate::native_files::FileReceiveFolder,
        path: PathBuf,
    ) -> Result<(), ClientError> {
        use std::os::unix::ffi::OsStrExt;

        let _writer = self.writer.lock().await;
        let mut tx = PolicyWrite::lock(self).await;
        let base = tx.access()?;
        let generation = self.receiver.lock().unwrap().generation;
        let external = self.files.has_external_backend();
        // A saved opt-in may be inactive because its old folder vanished.
        // Change that binding too, but do not activate the receiver here.
        let relocate = !external && tx.services.image.local.linux_receiver.is_some();
        let mut commit = PolicyCommit::prepare(&mut tx.services, None)?;
        commit.image.local.linux_receive_folder = Some(folder.clone());
        if relocate {
            commit.image.local.linux_receiver = Some(path.as_os_str().as_bytes().to_vec());
        }
        drop(tx);
        let staged = commit.stage_async().await?;
        let mut tx = PolicyWrite::lock(self).await;
        tx.require_current(&base)?;
        let mut current = self.receiver.lock().unwrap();
        if current.generation != generation || self.files.has_external_backend() != external {
            return Err("file receiver changed during folder selection".into());
        }
        let ((), sync) = staged.publish(
            &mut tx.services,
            &tx.node,
            &self.files,
            Some(Box::new(|| {
                current.preference = folder;
                if relocate {
                    self.files.set_receive_directory(path);
                }
            })),
            || (),
        )?;
        tx.sync = Some(sync);
        Ok(())
    }

    /// The edit is pure: if membership or the ledger changed while flushing
    /// the candidate, derive it again rather than publishing a stale decision.
    pub(crate) async fn commit_desktop_stream<T, R>(
        &self,
        edit: impl Fn(&ServiceAccess) -> Result<(Option<ServiceAction>, T), ClientError>,
        apply: impl FnOnce(T, &ServiceAccess) -> R,
    ) -> Result<R, ClientError> {
        let _writer = self.writer.lock().await;
        loop {
            let (base, next, value, commit) = {
                let node = self.node.lock().await;
                let mut services = self.services.lock().await;
                services.require_verified_policy()?;
                let access = services.access_shared(&node)?;
                let (action, value) = edit(&access)?;
                let Some(action) = action else {
                    return Ok(apply(value, &access));
                };
                let next = Self::prepare_action(&node, &access, action)?;
                let commit = PolicyCommit::prepare(&mut services, Some(next.clone()))?;
                (access, next, value, commit)
            };
            let staged = commit.stage_async().await?;

            let node = self.node.lock().await;
            let mut services = self.services.lock().await;
            if !Arc::ptr_eq(&base, &services.access_shared(&node)?) {
                continue;
            }
            let (result, sync) = staged.publish(&mut services, &node, &self.files, None, || {
                apply(value, &next)
            })?;
            services.notify_service_sync();
            drop(services);
            drop(node);
            drop(sync);
            return Ok(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saved_notification_master_does_not_restore_a_capture_host() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("node");
        let client = crate::native_pairing::test_delivery::issuer(&path)
            .await
            .unwrap();
        client.enable_notifications().await.unwrap();
        client.close().await.unwrap();

        let client = crate::native_client::NativeClient::open(&path, std::net::Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(client.notification_status().enabled);
        let state = client.local_service_snapshot(false, false).await.unwrap();
        let row = state.state(Service::Notifications).unwrap();
        assert!(row.configured);
        assert!(!row.supported && !row.active);
        let declaration = state
            .access
            .current_declaration(state.access.local, Service::Notifications)
            .unwrap();
        assert!(!declaration.capable && !declaration.enabled);
        client.close().await.unwrap();
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_receive_folder_commits_preference_with_the_binding() {
        use crate::native_client::{FileReceiveFolder, NativeClient};
        use std::{fs, net::Ipv4Addr};

        let base = tempfile::tempdir().unwrap();
        let profile = base.path().join("node");
        let a = base.path().join("original");
        let b = base.path().join("replacement");
        for path in [&a, &b] {
            fs::create_dir(path).unwrap();
        }
        let config = crate::native_pairing::test_delivery::local_resources();
        let client = NativeClient::create_with_resources(&profile, Ipv4Addr::LOCALHOST, config)
            .await
            .unwrap();
        client
            .export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        client.acknowledge_recovery_saved().await.unwrap();

        let first = FileReceiveFolder::ChosenDirectory(a.clone());
        let second = FileReceiveFolder::ChosenDirectory(b.clone());
        client.set_file_receive_folder(first.clone()).await.unwrap();
        client.enable_preferred_files().await.unwrap();
        client.runtime().services.lock().await.fault = CommitFault::BeforeWrite;
        assert!(
            client
                .set_file_receive_folder(second.clone())
                .await
                .is_err()
        );
        assert_eq!(
            client.file_receive_folder().unwrap(),
            (first.clone(), a.canonicalize().unwrap())
        );
        client.disable_files().await.unwrap();
        client.enable_preferred_files().await.unwrap();
        assert_eq!(
            client.file_receive_folder().unwrap(),
            (first, a.canonicalize().unwrap())
        );

        client.runtime().services.lock().await.fault = CommitFault::LostReply;
        client
            .set_file_receive_folder(second.clone())
            .await
            .unwrap();
        assert_eq!(
            client.file_receive_folder().unwrap(),
            (second.clone(), b.canonicalize().unwrap())
        );
        client.close().await.unwrap();

        let reopened = NativeClient::open(&profile, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(reopened.files_enabled());
        assert_eq!(
            reopened.file_receive_folder().unwrap(),
            (second, b.canonicalize().unwrap())
        );
        reopened.close().await.unwrap();
    }
}

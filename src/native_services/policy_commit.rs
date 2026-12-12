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
    desktop_input: Option<bool>,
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
        if self.local.desktop_input.is_none() && self.local.virtual_network.is_none() {
            Ok(serde_json::to_vec(&self.records)?)
        } else {
            Ok(serde_json::to_vec(self)?)
        }
    }
}

impl NativeServices {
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

/// The callback owns the host state fence until the decision. Dropping the
/// edit releases that fence without changing the host.
pub(crate) struct LocalPolicyEdit<'a> {
    change: LocalChange,
    apply: Box<dyn FnOnce() + 'a>,
}

enum LocalChange {
    DesktopInput(bool),
    VirtualNetwork(LocalSettings),
}

impl<'a> LocalPolicyEdit<'a> {
    pub(crate) fn desktop_input(enabled: bool, apply: impl FnOnce() + 'a) -> Self {
        Self {
            change: LocalChange::DesktopInput(enabled),
            apply: Box::new(apply),
        }
    }

    pub(crate) fn virtual_network(settings: LocalSettings, apply: impl FnOnce() + 'a) -> Self {
        Self {
            change: LocalChange::VirtualNetwork(settings),
            apply: Box::new(apply),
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
        // The signed candidate already owns its originals. Copy them on
        // the staging worker, not while holding the live projection.
        let records = if access.is_some() {
            Vec::new()
        } else {
            services.image.records.clone()
        };
        Ok(Self {
            path: services.path.clone(),
            image: PolicyImage {
                records,
                local: services.image.local.clone(),
            },
            access,
            #[cfg(test)]
            fault: std::mem::take(&mut services.fault),
        })
    }

    pub(super) fn save_locked(
        services: &mut NativeServices,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        access: ServiceAccess,
    ) -> Result<(), ClientError> {
        let staged = Self::prepare(services, Some(access))?.stage()?;
        staged.publish(services, node, files, None, || ()).map(drop)
    }

    async fn stage_async(self) -> Result<StagedPolicy, ClientError> {
        let staged = tokio::task::spawn_blocking(move || self.stage()).await??;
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
                Ok(saved) if saved == services.image => return Err(error.into()),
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
        services.image = commit.image;
        // Release the host fence before enforcing access on the same host.
        if let Some(install_local) = install_local {
            install_local();
        }
        if let Some(access) = commit.access {
            *services.access_projection.get_mut().unwrap() = None;
            PolicyCommits::publish_access(services, node, files, access);
        }
        let result = after_access();
        Ok((
            result,
            DirectorySync {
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
    path: PathBuf,
    #[cfg(test)]
    fail: bool,
}

impl Drop for DirectorySync {
    fn drop(&mut self) {
        let synced = crate::native_files::sync_directory(&self.path);
        #[cfg(test)]
        let synced = if self.fail {
            Err(io::Error::other("directory sync failed"))
        } else {
            synced
        };
        if let Err(error) = synced {
            tracing::warn!(%error, "policy committed; directory sync failed");
        }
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
    ) -> Result<(Self, StagedPolicy), ClientError> {
        let base = self.access()?;
        let mut commit = PolicyCommit::prepare(&mut self.services, next)?;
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
            local.map(|edit| edit.apply),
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
        let (mut tx, staged) = self.stage(Some(next), None).await?;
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
        let (mut tx, staged) = self.stage(next, enabled).await?;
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

    pub(super) fn save_fenced(
        &mut self,
        next: Option<ServiceAccess>,
        local: LocalPolicyEdit<'_>,
    ) -> Result<(), ClientError> {
        let mut commit = PolicyCommit::prepare(&mut self.services, next)?;
        match &local.change {
            LocalChange::DesktopInput(enabled) => commit.image.local.desktop_input = Some(*enabled),
            LocalChange::VirtualNetwork(settings) => {
                commit.image.local.virtual_network = Some(settings.clone());
            }
        }
        self.publish(commit.stage()?, Some(local))
    }

    pub(super) async fn declare_files(self, edit: FileDeclaration) -> Result<Self, ClientError> {
        let policy = self.policy;
        let files = &policy.files;
        let generation = match edit {
            FileDeclaration::Enable(generation) => generation,
            _ => *policy.receive_generation.lock().unwrap(),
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
        if *policy.receive_generation.lock().unwrap() != generation {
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
        let (mut tx, staged) = match next {
            Some(next) => {
                let (tx, staged) = self.stage(Some(next), None).await?;
                (tx, Some(staged))
            }
            None => (self, None),
        };
        let current = policy.receive_generation.lock().unwrap();
        if *current != generation {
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

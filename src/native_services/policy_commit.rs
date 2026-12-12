//! The only replacement of services.records. Management has its own commit
//! boundary; a staged service edit must revalidate that view before publication.
use super::{
    ClientError, NativeFiles, NativeNetwork, NativeServices, PolicyCommits, ServiceAccess,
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
        let records = match &access {
            Some(access) => access.ledger.records().to_vec(),
            None => services.image.records.clone(),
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

    pub(super) fn save(
        services: &mut NativeServices,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        access: Option<ServiceAccess>,
        local: Option<LocalPolicyEdit<'_>>,
    ) -> Result<(), ClientError> {
        if access.is_none() && local.is_none() {
            return Ok(());
        }
        let mut commit = Self::prepare(services, access)?;
        let apply = local.map(|edit| {
            match edit.change {
                LocalChange::DesktopInput(enabled) => {
                    commit.image.local.desktop_input = Some(enabled);
                }
                LocalChange::VirtualNetwork(settings) => {
                    commit.image.local.virtual_network = Some(settings);
                }
            }
            edit.apply
        });
        let staged = commit.stage()?;
        #[cfg(feature = "miocube-test-hooks")]
        if apply.is_some() && std::mem::take(&mut services.fail_next_local_replace) {
            return Err(io::Error::other("policy replacement interrupted").into());
        }
        staged.publish(services, node, files, apply, || ())
    }

    fn stage(self) -> Result<StagedPolicy, ClientError> {
        #[cfg(test)]
        if matches!(self.fault, CommitFault::BeforeWrite) {
            return Err(io::Error::other("policy write interrupted").into());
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
    ) -> Result<R, ClientError> {
        let Self { commit, file } = self;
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
        // Rename already committed the entire image. A directory flush error
        // affects power-loss durability, not which revision is live. Returning
        // an abort here would let callers undo a committed host transition.
        let synced = crate::native_files::sync_directory(&node.directory);
        #[cfg(test)]
        let synced = match commit.fault {
            CommitFault::DirectorySync => Err(io::Error::other("directory sync failed")),
            _ => synced,
        };
        if let Err(error) = synced {
            tracing::warn!(%error, "policy committed; directory sync failed");
        }
        Ok(result)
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
            let staged = tokio::task::spawn_blocking(move || commit.stage()).await??;
            #[cfg(test)]
            staged.pause_if_requested().await;

            let node = self.node.lock().await;
            let mut services = self.services.lock().await;
            if !Arc::ptr_eq(&base, &services.access_shared(&node)?) {
                continue;
            }
            let result = staged.publish(&mut services, &node, &self.files, None, || {
                apply(value, &next)
            })?;
            services.notify_service_sync();
            return Ok(result);
        }
    }
}

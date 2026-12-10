//! Node hosting, transport selection, and the UI-facing command/snapshot boundary.

#[cfg(windows)]
use super::runtime::supervise_companion_siblings;
use super::{
    Action, BackupExportState, Device, NetcheckState, OneShotSecret, OneShotSecretKind,
    PendingRequest, RecoveryCardSource, RuntimeMode, Snapshot, Stage, VerifyRecoveryOutcome,
    WorkerOptions,
};
#[cfg(windows)]
use super::{ActiveClient, Worker};
use crate::diagnostics;
#[cfg(any(windows, test))]
use crate::{links, shares};

#[cfg(any(windows, test))]
use miocube_types::links::LinkThroughputMode;
use miocube_types::{
    DigestId, MemberAccess,
    clipboard::ClipboardStatus,
    host_ipc::{
        AclService, HostControl, LocalApiErrorCode as Code, LocalApiResponse as ApiResponse,
        LocalApiSecret, NetcheckReport, RecoveryPassphrase, ServiceClipboardSnapshot, ServiceNodeStage,
        ServiceUiSnapshot, UserControlRequest, UserControlResponse,
    },
};
use miopunch_native_probe::{
    admission_progress::ApplicationProgress,
    client_host::HostLease,
    invitation_pairing::PairingInfo,
    local_api::host_features,
    manual_admission::{AdmissionRequest, AdmissionStage},
    native_client::{ClientError, ClientInvitation, DeviceAlias, NativeClient},
    native_pairing::NativePairing,
    service_policy::{RuleStatus, Service},
    windows_service::{ipc::IpcError, user_bridge::UserControlClient},
};
#[cfg(any(windows, test))]
use miopunch_native_probe::{
    management_auth::NetworkAnchor,
    native_client::{
        EndpointId, LinkThroughputFailure, LinkThroughputResult, LinkThroughputStopReason,
        MemberLinks, MemberPing, MemberPingStage, OwnedFileSelection,
    },
};
use serde_json::Value;
use std::{
    future::{Future, pending},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
#[cfg(any(windows, test))]
use tokio::sync::mpsc::UnboundedSender;

#[cfg(any(windows, test))]
mod standalone_api;

#[cfg(windows)]
#[derive(Default)]
pub(crate) struct ActiveHandle {
    client: std::sync::Weak<NativeClient>,
    control: Option<Arc<UserControlClient>>,
    pub(super) runtime: Option<tokio::runtime::Handle>,
}

#[cfg(windows)]
impl Worker {
    pub(crate) fn force_release_desktop_input(&self) -> Option<crate::desktop_input::ViewState> {
        // Reclaim must not wait behind a layout save or another network action.
        let (service_control, runtime) = {
            let active = self.active_client.lock().unwrap();
            // The close path takes this same lock before consuming the native client.
            if let Some(client) = active.client.upgrade() {
                client.force_release_desktop_input();
                let mut snapshot = self.state.lock().unwrap();
                snapshot
                    .desktop_input
                    .refresh_status(client.desktop_input_status());
                return Some(snapshot.desktop_input.clone());
            }
            (active.control.clone(), active.runtime.clone())
        };
        if let (Some(control), Some(handle)) = (service_control, runtime) {
            if !control.try_force_release_desktop_input() {
                handle.spawn(async move {
                    let _ = control.force_release_desktop_input().await;
                });
            }
            let snapshot = self.state.lock().unwrap();
            return Some(snapshot.desktop_input.clone());
        }
        None
    }
}

async fn rpc(
    control: &dyn HostControl,
    request: UserControlRequest,
) -> Result<UserControlResponse, ClientError> {
    match control
        .call(request)
        .await
        .map_err(|error| error.to_string())?
    {
        UserControlResponse::Error { message } => Err(message.into()),
        UserControlResponse::CodedError { code, message } => {
            Err(format!("{code}: {message}").into())
        }
        response => Ok(response),
    }
}

async fn rpc_ok(control: &dyn HostControl, request: UserControlRequest) -> Result<(), ClientError> {
    match rpc(control, request).await? {
        UserControlResponse::Ok | UserControlResponse::Message { .. } => Ok(()),
        _ => Err("后台服务返回了意外的控制响应".into()),
    }
}

async fn rpc_code(
    control: &dyn HostControl,
    request: UserControlRequest,
) -> Result<String, ClientError> {
    match rpc(control, request).await? {
        UserControlResponse::Code { code } => Ok(code),
        _ => Err("后台服务返回了意外的二维码响应".into()),
    }
}

/// The live command target. Node startup and connection state are owned by Controller.
pub(crate) enum NodeBackend<'a> {
    Standalone(&'a NativeClient),
    Service(&'a dyn HostControl),
}

pub(crate) enum ClipboardCommand {
    Enabled(bool),
    Access(String, bool),
}

impl NodeBackend<'_> {
    pub(crate) async fn clipboard(&self, command: ClipboardCommand) -> Result<(), ClientError> {
        match self {
            Self::Standalone(client) => match command {
                ClipboardCommand::Enabled(true) => client.enable_clipboard().await.map(|_| ()),
                ClipboardCommand::Enabled(false) => client.disable_clipboard().await,
                ClipboardCommand::Access(peer, allowed) => {
                    set_clipboard_access(client, &peer, allowed).await
                }
            },
            Self::Service(control) => {
                let request = match command {
                    ClipboardCommand::Enabled(enabled) => {
                        UserControlRequest::SetClipboardEnabled { enabled }
                    }
                    ClipboardCommand::Access(peer, allowed) => {
                        UserControlRequest::SetClipboardAccess { peer, allowed }
                    }
                };
                rpc_ok(*control, request).await
            }
        }
    }

    async fn export_recovery(
        &self,
        path: &Path,
        passphrase: LocalApiSecret,
    ) -> Result<(), ClientError> {
        match self {
            Self::Standalone(client) => {
                client
                    .export_recovery_card_to(path, Some(&passphrase))
                    .await
            }
            Self::Service(control) => {
                if !control.supports_encrypted_recovery_export() {
                    return Err("请先更新 MioCube 后台服务，再导出加密恢复卡。".into());
                }
                let UserControlResponse::RecoveryCard { card_text } = rpc(
                    *control,
                    UserControlRequest::ExportRecoveryCard {
                        passphrase: passphrase.clone(),
                    },
                )
                .await?
                else {
                    return Err("后台服务返回了意外的恢复卡导出响应".into());
                };
                // Session 0 renders the encrypted card; only the companion gets the user path.
                let path = path.to_owned();
                tokio::task::spawn_blocking(move || -> Result<(), ClientError> {
                    // Reject a response that is not encrypted with the requested
                    // passphrase before writing or acknowledging it.
                    miopunch_native_probe::recovery_card::RecoveryCard::import_encrypted(
                        &card_text,
                        &passphrase,
                    )
                    .map_err(|_| "后台服务返回的恢复卡无法用此口令解密。请确认后台服务版本。")?;
                    miopunch_native_probe::windows_service::user_bridge::write_recovery_card_file(
                        &path, &card_text,
                    )?;
                    Ok(())
                })
                .await??;
                rpc_ok(*control, UserControlRequest::MarkRecoveryExported).await
            }
        }
    }

    #[cfg(any(windows, test))]
    async fn export_diagnostic_log(&self, path: PathBuf) -> Result<(), ClientError> {
        let Self::Service(control) = self else {
            return Err("没有可导出的后台日志。".into());
        };
        let request = UserControlRequest::ExportRedactedServiceLog {
            max_bytes: Some(256 * 1024),
        };
        let UserControlResponse::RedactedLog { text } = rpc(*control, request).await? else {
            return Err("后台服务返回了意外的日志导出响应".into());
        };
        tokio::task::spawn_blocking(move || std::fs::write(path, text)).await??;
        Ok(())
    }
}

#[cfg(any(windows, test))]
impl NodeBackend<'_> {
    async fn files_access(&self, peer: String, allowed: bool) -> Result<(), ClientError> {
        match self {
            Self::Standalone(client) => {
                let mut policy = files_policy(&client.service_status().await?)?;
                let peer = peer.parse()?;
                if allowed {
                    policy.rule.denied.remove(&peer);
                    policy.rule.allowed.insert(peer);
                } else {
                    policy.rule.allowed.remove(&peer);
                    policy.rule.denied.insert(peer);
                }
                client
                    .set_service_rule(policy.provider, Service::Files, policy.revision, policy.rule)
                    .await?;
                Ok(())
            }
            Self::Service(control) => {
                rpc_ok(*control, UserControlRequest::SetFilesAccess { peer, allowed }).await
            }
        }
    }

    pub(crate) async fn desktop_input(
        &self,
        action: crate::desktop_input::Action,
    ) -> Result<(), ClientError> {
        match self {
            Self::Standalone(client) => action.run(client).await,
            Self::Service(control) => action.run_via_service(*control).await,
        }
        .map_err(|error| crate::desktop_input::settings_error(&error).into())
    }
}

#[cfg(any(windows, test))]
impl crate::desktop_input::Action {
    pub(crate) async fn run(self, client: &NativeClient) -> Result<(), ClientError> {
        match self {
            Self::Enable(enabled) => client.set_desktop_input_enabled(enabled).await,
            Self::ForceRelease => {
                client.force_release_desktop_input();
                Ok(())
            }
            Self::Arrange { peer, edge, offset } => {
                client
                    .arrange_desktop_input(peer.parse()?, edge, offset)
                    .await
            }
            Self::Permit { peer, allowed } => {
                client
                    .set_desktop_input_permission(peer.parse()?, allowed)
                    .await
            }
            Self::Refresh(peer) => {
                let _ = client.refresh_desktop_input_display(peer.parse()?).await;
                Ok(())
            }
            Self::Save {
                edit_session_id: _edit_session_id,
                placements,
                version,
                done,
            } => {
                let result = client.save_desktop_input_layout(placements, version).await;
                let _ = done.send(
                    result
                        .as_ref()
                        .copied()
                        .map_err(|error| crate::desktop_input::settings_error(error).into()),
                );
                result.map(|_| ())
            }
        }
    }

    pub(crate) async fn run_via_service(
        self,
        client: &dyn miocube_types::host_ipc::HostControl,
    ) -> Result<(), ClientError> {
        use miocube_types::host_ipc::{PlacementDto, UserControlRequest, UserControlResponse};
        match self {
            Self::Enable(enabled) => {
                match client
                    .call(UserControlRequest::SetDesktopInputEnabled { enabled })
                    .await
                    .map_err(|e| ClientError::from(e.to_string()))?
                {
                    UserControlResponse::Ok => Ok(()),
                    UserControlResponse::Error { message } => Err(message.into()),
                    _ => Err("后台服务返回了意外的键鼠响应".into()),
                }
            }
            Self::ForceRelease => {
                let _ = client.try_force_release_desktop_input();
                Ok(())
            }
            Self::Arrange { peer, edge, offset } => {
                match client
                    .call(UserControlRequest::ArrangeDesktopInput { peer, edge, offset })
                    .await
                    .map_err(|e| ClientError::from(e.to_string()))?
                {
                    UserControlResponse::Ok => Ok(()),
                    UserControlResponse::Error { message } => Err(message.into()),
                    _ => Err("后台服务返回了意外的键鼠响应".into()),
                }
            }
            Self::Permit { peer, allowed } => {
                match client
                    .call(UserControlRequest::SetDesktopInputPermission { peer, allowed })
                    .await
                    .map_err(|e| ClientError::from(e.to_string()))?
                {
                    UserControlResponse::Ok => Ok(()),
                    UserControlResponse::Error { message } => Err(message.into()),
                    _ => Err("后台服务返回了意外的键鼠响应".into()),
                }
            }
            Self::Refresh(peer) => {
                let _ = client
                    .call(UserControlRequest::RefreshDesktopInputDisplay { peer })
                    .await;
                Ok(())
            }
            Self::Save {
                edit_session_id: _edit_session_id,
                placements,
                version,
                done,
            } => {
                let rpc = client
                    .call(UserControlRequest::SaveDesktopInputLayout {
                        placements: placements.iter().map(PlacementDto::from).collect(),
                        version: version.map(|(rev, vk)| (rev, vk.to_string())),
                    })
                    .await
                    .map_err(|e| e.to_string());
                let result: Result<
                    miopunch_native_probe::desktop_input::DesktopLayoutVersion,
                    String,
                > = match rpc {
                    Ok(UserControlResponse::LayoutVersion { version: (rev, vk) }) => vk
                        .parse()
                        .map(|parsed| (rev, parsed))
                        .map_err(|err: _| format!("invalid layout version key: {err}")),
                    Ok(UserControlResponse::Error { message }) => Err(message),
                    Ok(_) => Err("后台服务返回了意外的布局保存响应".into()),
                    Err(err) => Err(err),
                };
                let _ = done.send(result.clone());
                result.map(|_| ()).map_err(ClientError::from)
            }
        }
    }
}

/// Fields common to both node hosts. Host-specific state is applied separately.
pub(crate) struct UiSnapshot {
    pub(crate) stage: super::Stage,
    pub(crate) devices: Vec<Device>,
    pub(crate) requests: Vec<super::PendingRequest>,
    pub(crate) display_name: Option<String>,
    pub(crate) has_device_alias: bool,
    pub(crate) administrator: bool,
    pub(crate) holds_genesis: bool,
    pub(crate) clipboard: Option<crate::clipboard::Panel>,
}

impl UiSnapshot {
    pub(crate) fn apply(self, state: &mut super::Snapshot) {
        state.administrator = self.administrator;
        state.holds_genesis = self.holds_genesis;
        state.devices = self.devices;
        state.requests = self.requests;
        state.display_name = self.display_name;
        state.has_device_alias = self.has_device_alias;
        state.stage = self.stage;
        state.clipboard = self.clipboard.map(|mut next| {
            next.sync_error_from(state.clipboard.as_ref());
            next
        });
    }
}

pub(crate) struct ClipboardSnapshot {
    pub(crate) status: ClipboardStatus,
    pub(crate) peers: Vec<(String, bool)>,
}

fn local_service_policy(
    status: &Value,
    name: &str,
    missing: &'static str,
) -> Result<RuleStatus, ClientError> {
    let service = status["services"]
        .as_array()
        .and_then(|services| services.iter().find(|entry| entry["service"] == name))
        .ok_or(missing)?;
    Ok(serde_json::from_value(service["policy"].clone())?)
}

fn clipboard_policy(status: &Value) -> Result<RuleStatus, ClientError> {
    local_service_policy(status, "clipboard", "找不到本机的剪贴板权限")
}

#[cfg(any(windows, test))]
fn files_policy(status: &Value) -> Result<RuleStatus, ClientError> {
    local_service_policy(status, "files", "找不到本机的文件接收权限")
}

fn clipboard_snapshot(
    status: ClipboardStatus,
    policy: Option<RuleStatus>,
    devices: &[Device],
) -> Result<ClipboardSnapshot, ClientError> {
    let mut peers = Vec::new();
    if status.capability.read && status.capability.write {
        let policy = policy.ok_or("找不到本机的剪贴板权限")?;
        for device in devices.iter().filter(|device| !device.own) {
            let key = device.id.parse()?;
            peers.push((device.id.clone(), policy.rule.allows_member(key)));
        }
    }
    Ok(ClipboardSnapshot { status, peers })
}

pub(crate) async fn read_clipboard(
    client: &NativeClient,
    devices: &[Device],
) -> Result<ClipboardSnapshot, ClientError> {
    let status: ClipboardStatus = serde_json::from_value(client.clipboard_status().await?)?;
    let policy = if status.capability.read && status.capability.write {
        Some(clipboard_policy(&client.service_status().await?)?)
    } else {
        None
    };
    clipboard_snapshot(status, policy, devices)
}

pub(crate) fn clipboard_from_service(
    snapshot: &ServiceClipboardSnapshot,
    devices: &[Device],
) -> Result<ClipboardSnapshot, ClientError> {
    let status: ClipboardStatus = serde_json::from_value(snapshot.clipboard_status.clone())?;
    let policy = if status.capability.read && status.capability.write {
        Some(clipboard_policy(&snapshot.service_status)?)
    } else {
        None
    };
    clipboard_snapshot(status, policy, devices)
}

pub(crate) async fn set_clipboard_access(
    client: &NativeClient,
    peer: &str,
    allowed: bool,
) -> Result<(), ClientError> {
    let mut policy = clipboard_policy(&client.service_status().await?)?;
    let peer = peer.parse()?;
    if allowed {
        policy.rule.denied.remove(&peer);
        policy.rule.allowed.insert(peer);
    } else {
        policy.rule.denied.insert(peer);
    }
    client
        .set_service_rule(
            policy.provider,
            Service::Clipboard,
            policy.revision,
            policy.rule,
        )
        .await?;
    Ok(())
}

#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct FileController {
    selection: Option<(shares::SelectionRef, FileSelection)>,
    next_selection: u64,
    rates: shares::RateTracker,
}

#[cfg(any(windows, test))]
enum FileSelection {
    Opened(OwnedFileSelection),
    Paths(Vec<PathBuf>),
}

#[cfg(any(windows, test))]
impl FileController {
    #[cfg(test)]
    pub(crate) async fn open_external_selection(
        paths: Vec<PathBuf>,
    ) -> Result<OwnedFileSelection, ClientError> {
        Self::open_external_selection_cancellable(
            paths,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
    }

    #[cfg(any(windows, test))]
    pub(crate) async fn open_external_selection_cancellable(
        paths: Vec<PathBuf>,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<OwnedFileSelection, ClientError> {
        let files = OwnedFileSelection::open_cancellable(paths, cancelled).await?;
        if let Some(error) = files.source_error() {
            return Err(error.to_owned().into());
        }
        Ok(files)
    }

    #[cfg(any(windows, test))]
    pub(crate) fn commit_external_selection(
        &mut self,
        result: Result<OwnedFileSelection, ClientError>,
        done: std::sync::mpsc::Sender<Result<(), String>>,
    ) -> Result<(), ClientError> {
        match result {
            Ok(files) => {
                if done.send(Ok(())).is_err() {
                    drop(files);
                    return Err("系统分享已结束，请重新选择文件。".into());
                }
                self.set_selection(files);
                Ok(())
            }
            Err(error) => {
                let _ = done.send(Err(error.to_string()));
                Err(error)
            }
        }
    }

    pub(crate) fn set_selection(&mut self, files: OwnedFileSelection) {
        let names = files.names().map(str::to_owned).collect();
        self.replace_selection(names, FileSelection::Opened(files));
    }

    fn set_paths(&mut self, paths: Vec<PathBuf>) {
        let names = paths
            .iter()
            .map(|path| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        self.replace_selection(names, FileSelection::Paths(paths));
    }

    fn replace_selection(&mut self, names: Vec<String>, files: FileSelection) {
        self.next_selection += 1;
        self.selection = Some((
            shares::SelectionRef {
                id: self.next_selection,
                names,
            },
            files,
        ));
    }

    fn clear_selection(&mut self) {
        self.selection = None;
    }

    #[cfg(test)]
    pub(crate) fn selection_names(&self) -> Option<&[String]> {
        self.selection
            .as_ref()
            .map(|(selected, _)| selected.names.as_slice())
    }

    pub(crate) async fn perform(
        &mut self,
        host: &NodeBackend<'_>,
        action: shares::Action,
    ) -> Result<(), ClientError> {
        use shares::Action;
        match action {
            Action::Select(paths) => {
                // In-process selections are opened asynchronously by the worker.
                self.set_paths(paths);
                Ok(())
            }
            Action::Clear(id) => {
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|(selected, _)| selected.id == id)
                {
                    self.clear_selection();
                }
                Ok(())
            }
            Action::Submit { selection, peer } => self.submit(host, selection, peer).await,
            Action::SavedPath { task, reply } => {
                let result = match host {
                    NodeBackend::Standalone(client) => client.saved_file_path(&task).await,
                    NodeBackend::Service(control) => {
                        match rpc(*control, UserControlRequest::SavedFilePath { task }).await {
                            Ok(UserControlResponse::SavedFilePath { path: Some(path) }) => Ok(path),
                            Ok(UserControlResponse::SavedFilePath { path: None }) => {
                                Err("找不到已保存的文件路径".into())
                            }
                            Ok(_) => Err("后台服务返回了意外的文件路径响应".into()),
                            Err(error) => Err(error),
                        }
                    }
                };
                let _ = reply.send(result);
                Ok(())
            }
            Action::CancelShare(group) => match host {
                NodeBackend::Standalone(client) => client.cancel_file_share(group).map(|_| ()),
                NodeBackend::Service(control) => {
                    rpc_ok(*control, UserControlRequest::CancelFileShare { group }).await
                }
            },
            Action::Receive(enabled) => match host {
                NodeBackend::Standalone(client) => {
                    if enabled {
                        client.enable_preferred_files().await
                    } else {
                        client.disable_files().await
                    }
                }
                NodeBackend::Service(control) => {
                    rpc_ok(*control, UserControlRequest::SetFilesEnabled { enabled }).await
                }
            }
            .map_err(|error| {
                if enabled {
                    format!("无法开启文件接收：{error}").into()
                } else {
                    error
                }
            }),
            Action::Access(peer, allowed) => host.files_access(peer, allowed).await,
            Action::SetReceiveFolder(folder) => match host {
                NodeBackend::Standalone(client) => {
                    client.set_file_receive_folder(folder).await.map(|_| ())
                }
                NodeBackend::Service(control) => {
                    rpc_ok(
                        *control,
                        UserControlRequest::SetFileReceiveFolder {
                            folder: (&folder).into(),
                        },
                    )
                    .await
                }
            }
            .map_err(|error| format!("接收目录未更改：{error}").into()),
            Action::Cancel(task) => match host {
                NodeBackend::Standalone(client) => client.cancel_file(&task).map(|_| ()),
                NodeBackend::Service(control) => {
                    rpc_ok(*control, UserControlRequest::CancelFile { task }).await
                }
            },
            Action::Abandon(task) => match host {
                NodeBackend::Standalone(client) => client.abandon_file(&task),
                NodeBackend::Service(control) => {
                    rpc_ok(*control, UserControlRequest::AbandonFile { task }).await
                }
            },
            Action::ClearPartial(task) => match host {
                NodeBackend::Standalone(client) => client.clear_file_partial(&task).await,
                NodeBackend::Service(control) => {
                    rpc_ok(*control, UserControlRequest::ClearFilePartial { task }).await
                }
            },
            Action::CheckResult(task) => match host {
                NodeBackend::Standalone(client) => client.check_file_result(&task).await,
                NodeBackend::Service(control) => {
                    rpc_ok(*control, UserControlRequest::CheckFileResult { task }).await
                }
            },
            Action::Continue { task, source } => match host {
                NodeBackend::Standalone(client) => match source {
                    Some(path) => client.continue_file_from_path(&task, path).await,
                    None => client.continue_file(&task).await,
                },
                NodeBackend::Service(control) => {
                    #[cfg(windows)]
                    if let Some(path) = &source {
                        use miopunch_native_probe::windows_service::collab_files::CompanionFileDataClient;
                        let response = rpc(*control, UserControlRequest::GetUiSnapshot).await?;
                        let UserControlResponse::UiSnapshot { snapshot } = response else {
                            return Err("后台服务返回了意外的文件任务响应".into());
                        };
                        let peer = snapshot
                            .files
                            .and_then(|files| files.tasks.into_iter().find(|file| file.id == task))
                            .map(|file| file.peer)
                            .ok_or("后台服务找不到要继续的文件任务")?;
                        CompanionFileDataClient::authorize_windows_companion_share_paths(
                            &peer,
                            std::slice::from_ref(path),
                        )?;
                    }
                    rpc_ok(
                        *control,
                        UserControlRequest::ContinueFile { task, path: source },
                    )
                    .await
                }
            },
            Action::Decide { task, approve } => match host {
                NodeBackend::Standalone(client) => {
                    if approve {
                        client.approve_file(&task).map(|_| ())
                    } else {
                        client.reject_file(&task).map(|_| ())
                    }
                }
                NodeBackend::Service(control) => {
                    rpc_ok(*control, UserControlRequest::DecideFile { task, approve }).await
                }
            },
        }
    }

    async fn submit(
        &mut self,
        host: &NodeBackend<'_>,
        id: u64,
        peer: String,
    ) -> Result<(), ClientError> {
        let selection = self
            .selection
            .as_ref()
            .filter(|(selected, _)| selected.id == id);
        match (host, selection) {
            (NodeBackend::Standalone(client), Some((_, FileSelection::Opened(_)))) => {
                let peer = peer.parse()?;
                if !client.file_targets().await?.contains(&peer) {
                    return Err("该设备当前不可接收文件。".into());
                }
                let Some((_, FileSelection::Opened(files))) = self.selection.take() else {
                    unreachable!("checked opened selection");
                };
                client.submit_share(peer, files).await?;
            }
            (NodeBackend::Service(control), Some((_, FileSelection::Paths(paths)))) => {
                #[cfg(windows)]
                miopunch_native_probe::windows_service::collab_files::CompanionFileDataClient::
                    authorize_windows_companion_share_paths(&peer, paths)?;
                rpc_ok(
                    *control,
                    UserControlRequest::SubmitFileShare {
                        peer,
                        paths: paths.clone(),
                    },
                )
                .await?;
                self.clear_selection();
            }
            _ => return Err("请重新选择文件。".into()),
        }
        Ok(())
    }

    async fn read(&mut self, client: &NativeClient, devices: &[Device]) -> shares::Snapshot {
        let allowed_peers = client
            .service_status()
            .await
            .ok()
            .and_then(|status| files_policy(&status).ok())
            .map_or_else(Vec::new, |policy| {
                devices
                    .iter()
                    .filter(|device| {
                        !device.own
                            && device
                                .id
                                .parse()
                                .is_ok_and(|key| policy.rule.allows_member(key))
                    })
                    .map(|device| device.id.clone())
                    .collect()
            });
        let inventory = shares::Inventory {
            targets: client
                .file_targets()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|peer| peer.to_string())
                .collect(),
            receiving: client.files_enabled(),
            allowed_peers,
            receive_folder: Some(
                client
                    .file_receive_folder()
                    .map_err(|error| error.to_string()),
            ),
            shares: client.file_shares(),
            tasks: client.file_tasks(),
        };
        self.snapshot(inventory)
    }

    fn snapshot(&mut self, inventory: shares::Inventory) -> shares::Snapshot {
        let selection = self
            .selection
            .as_ref()
            .map(|(selected, _)| selected.clone());
        self.rates.snapshot(selection, inventory)
    }
}

#[cfg(any(windows, test))]
impl From<miocube_types::host_ipc::ServiceFilesSnapshot> for shares::Inventory {
    fn from(dto: miocube_types::host_ipc::ServiceFilesSnapshot) -> Self {
        Self {
            targets: dto.targets,
            receiving: dto.receiving,
            allowed_peers: dto.allowed_peers,
            receive_folder: dto
                .receive_folder
                .map(|result| result.map(|(folder, path)| (folder.into(), path))),
            shares: dto.shares.into_iter().map(Into::into).collect(),
            tasks: dto.tasks.into_iter().map(Into::into).collect(),
        }
    }
}

#[cfg(any(windows, test))]
fn start_ipc_ping(
    links: &mut links::Controller,
    control: Arc<UserControlClient>,
    view: Arc<Mutex<super::Snapshot>>,
    network: NetworkAnchor,
    peer: EndpointId,
) {
    let snapshot_seq = links.sequence();
    let peer_str = peer.to_string();
    links.start_ping_with(view, network, peer, Duration::from_secs(1), move || {
        let control = control.clone();
        let snapshot_seq = snapshot_seq.clone();
        let peer_str = peer_str.clone();
        async move {
            let resp = control
                .call(UserControlRequest::PingMember { peer: peer_str })
                .await;
            let mut seq = snapshot_seq.lock().await;
            *seq += 1;
            let failed = |stage, reason| MemberPing {
                request_id: 0,
                network,
                session_id: None,
                acquisition: None,
                total_time: Duration::ZERO,
                response_time: None,
                failure: Some(miopunch_native_probe::native_client::MemberPingFailure {
                    stage,
                    reason,
                }),
            };
            let (ping, links) = match resp {
                Ok(UserControlResponse::PingResult { ping, links }) => {
                    match MemberPing::try_from(ping) {
                        Ok(ping) => (ping, MemberLinks::try_from(links).ok()),
                        Err(_) => (
                            failed(MemberPingStage::Response, "解析测速结果失败".into()),
                            None,
                        ),
                    }
                }
                Ok(UserControlResponse::Error { message }) => {
                    (failed(MemberPingStage::Connect, message), None)
                }
                Ok(_) => (
                    failed(
                        MemberPingStage::Response,
                        "后台服务返回了意外的 Ping 响应".into(),
                    ),
                    None,
                ),
                Err(error) => (failed(MemberPingStage::Connect, error.to_string()), None),
            };
            (ping, *seq, links)
        }
    });
}

#[cfg(any(windows, test))]
fn start_native_ping(
    links: &mut links::Controller,
    client: Arc<NativeClient>,
    view: Arc<Mutex<super::Snapshot>>,
    network: NetworkAnchor,
    peer: EndpointId,
) {
    let snapshot_seq = links.sequence();
    links.start_ping_with(view, network, peer, Duration::from_secs(1), move || {
        let client = client.clone();
        let snapshot_seq = snapshot_seq.clone();
        async move {
            let result = client.ping_member(peer).await;
            let mut seq = snapshot_seq.lock().await;
            let current = client.member_links().await;
            *seq += 1;
            (result, *seq, Some(current))
        }
    });
}

#[cfg(any(windows, test))]
async fn run_ipc_throughput(
    control: Arc<UserControlClient>,
    peer: EndpointId,
    token: u64,
    mode: LinkThroughputMode,
    reporter: links::ThroughputReporter,
) -> Option<LinkThroughputResult> {
    use miocube_types::host_ipc::UserControlEvent;
    let mut events = control.subscribe_events();
    let started = control
        .call(UserControlRequest::StartLinkThroughput {
            token,
            peer: peer.to_string(),
            mode,
        })
        .await;
    if !matches!(started, Ok(UserControlResponse::Ok)) {
        return Some(LinkThroughputResult {
            mode,
            streams: 0,
            bytes: 0,
            elapsed_ms: 0,
            mb_per_sec: 0.0,
            mbps: 0.0,
            path_kind: None,
            rtt: None,
            lost_packets_delta: 0,
            path_switches: 0,
            stop_reason: LinkThroughputStopReason::Failed,
            failure: Some(LinkThroughputFailure::NotConnected),
            detail: None,
        });
    }
    loop {
        match events.recv().await {
            Ok(UserControlEvent::ThroughputSample {
                token: current,
                sample,
                ..
            }) if current == token => {
                if !reporter.sample(sample.into()) {
                    return None;
                }
            }
            Ok(UserControlEvent::ThroughputFinished {
                token: current,
                result,
                ..
            }) if current == token => {
                return Some(result.into());
            }
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
        }
    }
}

#[cfg(any(windows, test))]
pub(super) struct SelectionDone {
    id: u64,
    result: Result<OwnedFileSelection, ClientError>,
    #[cfg(windows)]
    external: Option<std::sync::mpsc::Sender<Result<(), String>>>,
}

#[cfg(any(windows, test))]
struct PendingSelection {
    id: u64,
    paths: Vec<PathBuf>,
    #[cfg(windows)]
    external: Option<std::sync::mpsc::Sender<Result<(), String>>>,
}

enum ClientBackend {
    Standalone,
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    // Service attachment is Windows-only outside tests.
    ServiceAttached {
        service_name: String,
        #[cfg(windows)]
        pipe_name: String,
        control: Option<Arc<UserControlClient>>,
    },
}

impl ClientBackend {
    fn require_control(&self) -> Result<&Arc<UserControlClient>, ClientError> {
        match self {
            Self::ServiceAttached {
                control: Some(control),
                ..
            } => Ok(control),
            _ => Err("后台服务控制连接尚未就绪，正在重试…".into()),
        }
    }

    fn command_target<'a>(
        &'a self,
        client: Option<&'a NativeClient>,
    ) -> Result<NodeBackend<'a>, ClientError> {
        match self {
            Self::Standalone => client
                .map(NodeBackend::Standalone)
                .ok_or_else(|| "节点尚未打开".into()),
            Self::ServiceAttached { .. } => {
                Ok(NodeBackend::Service(self.require_control()?.as_ref()))
            }
        }
    }
}

pub(super) type SnapshotResponse = Result<UserControlResponse, IpcError>;

#[derive(Default)]
pub(super) struct SnapshotPoll {
    request: Option<Pin<Box<dyn Future<Output = SnapshotResponse> + Send>>>,
    stale: bool,
    #[cfg(any(windows, test))]
    links_seq: u64,
}

impl SnapshotPoll {
    pub(super) async fn wait(&mut self) -> SnapshotResponse {
        match &mut self.request {
            Some(request) => request.await,
            None => pending().await,
        }
    }

    fn invalidate(&mut self) {
        // Keep the single RPC in flight, but don't apply an older view after a command.
        self.stale = self.request.is_some();
    }
}

async fn read_recovery_file(path: PathBuf) -> Result<LocalApiSecret, ClientError> {
    // Keep this aligned with the host's verification payload limit.
    const LIMIT: usize = 16 * 1024;
    tokio::task::spawn_blocking(move || -> Result<LocalApiSecret, ClientError> {
        use std::io::{ErrorKind, Read as _};

        let unavailable = "could not read the selected recovery card";
        let file = std::fs::File::open(path).map_err(|_| unavailable)?;
        if !file.metadata().map_err(|_| unavailable)?.is_file() {
            return Err(unavailable.into());
        }
        let mut text = String::with_capacity(LIMIT + 1);
        let read = file.take((LIMIT + 1) as u64).read_to_string(&mut text);
        let text = LocalApiSecret::from(text);
        read.map_err(|error| {
            if error.kind() == ErrorKind::InvalidData {
                "invalid recovery card text"
            } else {
                unavailable
            }
        })?;
        if text.len() > LIMIT {
            return Err("recovery card input is too large".into());
        }
        Ok(text)
    })
    .await
    .map_err(|_| "recovery card reader stopped")?
}

type FeatureTask<T> = tokio::task::JoinHandle<T>;

pub(super) enum SecretJobResult {
    Verification(VerifyRecoveryOutcome),
    Backup(Result<(), ClientError>),
}

pub(super) enum FeatureCompletion {
    Netcheck(Result<Result<NetcheckReport, ClientError>, tokio::task::JoinError>),
    Secret(Result<SecretJobResult, tokio::task::JoinError>),
}

#[derive(Default)]
pub(super) struct FeatureJobs {
    netcheck: Option<FeatureTask<Result<NetcheckReport, ClientError>>>,
    secret: Option<FeatureTask<SecretJobResult>>,
}

async fn wait_for_feature<T>(
    task: &mut Option<FeatureTask<T>>,
) -> Result<T, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => pending().await,
    }
}

impl FeatureJobs {
    pub(super) async fn wait(&mut self) -> FeatureCompletion {
        tokio::select! {
            result = wait_for_feature(&mut self.netcheck) => FeatureCompletion::Netcheck(result),
            result = wait_for_feature(&mut self.secret) => FeatureCompletion::Secret(result),
        }
    }

    async fn cancel_netcheck(&mut self) {
        if let Some(task) = self.netcheck.take() {
            task.abort();
            let _ = task.await;
        }
    }

    async fn cancel_secret(&mut self) {
        if let Some(task) = self.secret.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for FeatureJobs {
    fn drop(&mut self) {
        if let Some(task) = &self.netcheck {
            task.abort();
        }
        if let Some(task) = &self.secret {
            task.abort();
        }
    }
}

pub(super) struct Controller {
    #[cfg(any(windows, test))]
    base: PathBuf,
    path: PathBuf,
    options: WorkerOptions,
    backend: ClientBackend,
    pub(super) poll: SnapshotPoll,
    pub(super) features: FeatureJobs,
    state: Arc<Mutex<Snapshot>>,
    client: Option<Arc<NativeClient>>,
    #[cfg(windows)]
    active_client: ActiveClient,
    #[cfg(any(windows, test))]
    standalone_host: Option<Arc<standalone_api::StandaloneHost>>,
    pairing: Option<NativePairing>,
    invitation: Option<ClientInvitation>,
    sync_job: Option<tokio::task::JoinHandle<()>>,
    #[cfg(any(windows, test))]
    shares: FileController,
    #[cfg(any(windows, test))]
    selection_tx: UnboundedSender<SelectionDone>,
    #[cfg(any(windows, test))]
    selection_seq: u64,
    #[cfg(any(windows, test))]
    selection_active: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(any(windows, test))]
    selection_pending: Option<PendingSelection>,
    #[cfg(any(windows, test))]
    selection_task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(any(windows, test))]
    pub(super) closed: bool,
    #[cfg(windows)]
    desktop_input_error: bool,
    #[cfg(windows)]
    desktop_stream: Option<crate::desktop_stream::Controller>,
    #[cfg(any(windows, test))]
    links: crate::links::Controller,
    // Keep ownership while the worker lives, including when its window is hidden.
    lease: Option<HostLease>,
}

impl Controller {
    pub(super) fn new(
        base: PathBuf,
        options: WorkerOptions,
        state: Arc<Mutex<Snapshot>>,
        #[cfg(windows)] active_client: ActiveClient,
        #[cfg(any(windows, test))] selection_tx: UnboundedSender<SelectionDone>,
    ) -> Self {
        Self {
            path: base.join("node"),
            #[cfg(any(windows, test))]
            base,
            options,
            backend: ClientBackend::Standalone,
            poll: SnapshotPoll::default(),
            features: FeatureJobs::default(),
            state,
            client: None,
            #[cfg(windows)]
            active_client,
            #[cfg(any(windows, test))]
            standalone_host: None,
            pairing: None,
            invitation: None,
            sync_job: None,
            #[cfg(any(windows, test))]
            shares: Default::default(),
            #[cfg(any(windows, test))]
            selection_tx,
            #[cfg(any(windows, test))]
            selection_seq: 0,
            #[cfg(any(windows, test))]
            selection_active: None,
            #[cfg(any(windows, test))]
            selection_pending: None,
            #[cfg(any(windows, test))]
            selection_task: None,
            #[cfg(any(windows, test))]
            closed: false,
            #[cfg(windows)]
            desktop_input_error: false,
            #[cfg(windows)]
            desktop_stream: None,
            #[cfg(any(windows, test))]
            links: links::Controller::default(),
            lease: None,
        }
    }

    pub(super) fn change(&self, update: impl FnOnce(&mut Snapshot)) {
        update(&mut self.state.lock().expect("onboarding view state"));
    }

    fn set_client(&mut self, client: NativeClient) {
        let client = Arc::new(client);
        #[cfg(windows)]
        {
            self.desktop_input_error = false;
            self.active_client.lock().unwrap().client = Arc::downgrade(&client);
        }
        #[cfg(any(windows, test))]
        if let Some(host) = &self.standalone_host {
            host.publish(&client);
        }
        self.client = Some(client);
    }

    #[cfg(windows)]
    fn attach_service_control(&mut self, control: UserControlClient) {
        if let Some(previous) = self.service_control() {
            previous.disconnect();
        }
        supervise_companion_siblings(self.options.service_pipe_name.clone(), &control);
        self.attach_control(Arc::new(control));
    }

    #[cfg(any(windows, test))]
    pub(super) fn attach_control(&mut self, control: Arc<UserControlClient>) {
        let service_name = self.options.service_name.clone();
        #[cfg(windows)]
        let pipe_name = self.options.service_pipe_name.clone();
        #[cfg(windows)]
        {
            let mut active = self.active_client.lock().unwrap();
            active.client = std::sync::Weak::new();
            active.control = Some(Arc::clone(&control));
        }
        #[cfg(windows)]
        if self.desktop_stream.is_none() {
            let stream = crate::desktop_stream::Controller::new(&self.base, false);
            {
                let mut snapshot = self.state.lock().expect("onboarding view state");
                stream.seed_view(&mut snapshot.desktop_stream);
            }
            self.desktop_stream = Some(stream);
        }
        self.backend = ClientBackend::ServiceAttached {
            service_name: service_name.clone(),
            #[cfg(windows)]
            pipe_name,
            control: Some(control),
        };
        self.change(|state| {
            state.runtime_mode = RuntimeMode::ServiceAttached {
                service_name,
                pipe_connected: true,
                agent_active: false,
                agent_session_id: None,
            };
        });
    }

    fn node_backend(&self) -> Result<NodeBackend<'_>, ClientError> {
        self.backend.command_target(self.client.as_deref())
    }

    fn service_control(&self) -> Option<Arc<UserControlClient>> {
        match &self.backend {
            ClientBackend::ServiceAttached { control, .. } => control.clone(),
            ClientBackend::Standalone => None,
        }
    }

    fn is_service_attached(&self) -> bool {
        matches!(self.backend, ClientBackend::ServiceAttached { .. })
    }

    #[cfg(windows)]
    pub(super) fn can_serve_standalone_api(&self) -> bool {
        !self.is_service_attached() && self.lease.is_some()
    }

    fn mark_service_disconnected(&mut self, message: impl Into<String>) {
        let message = message.into();
        if let ClientBackend::ServiceAttached {
            service_name,
            control,
            ..
        } = &mut self.backend
        {
            let existing = control.take();
            let service_name = service_name.clone();
            self.poll = SnapshotPoll::default();
            #[cfg(windows)]
            {
                self.active_client.lock().unwrap().control = None;
            }
            let mut view = self.state.lock().expect("onboarding view state");
            let state = &mut *view;
            if let Some(existing) = existing {
                #[cfg(any(windows, test))]
                {
                    self.links.disconnect_probes(&mut state.links);
                    state.links.set_log_status(None, None);
                }
                #[cfg(windows)]
                state.desktop_stream.complete_open_request();
                existing.disconnect();
            }
            state.runtime_mode = RuntimeMode::ServiceAttached {
                service_name,
                pipe_connected: false,
                agent_active: false,
                agent_session_id: None,
            };
            if state.stage == Stage::Starting {
                state.stage = Stage::Unavailable;
            }
            let recorded = diagnostics::record_error(message);
            state.message = recorded
                .as_ref()
                .map(|entry| entry.text.clone())
                .unwrap_or_default();
            state.last_error = recorded;
            state.host_features = None;
            clear_one_shot(state);
            state.service_last_error = None;
        }
    }

    #[cfg(windows)]
    fn init_standalone_subsystems(&mut self) {
        self.links = crate::links::Controller::start(&self.base, &self.state);
        if self.desktop_stream.is_none() {
            let stream = crate::desktop_stream::Controller::new(&self.base, true);
            {
                let mut snapshot = self.state.lock().expect("onboarding view state");
                stream.seed_view(&mut snapshot.desktop_stream);
            }
            self.desktop_stream = Some(stream);
        }
    }

    #[cfg(not(windows))]
    fn init_standalone_subsystems(&mut self) {
        #[cfg(test)]
        {
            self.links = crate::links::Controller::start(&self.base, &self.state);
        }
    }

    pub(super) async fn open(&mut self) -> Result<(), ClientError> {
        #[cfg(windows)]
        if !self.options.standalone_only {
            use miopunch_native_probe::windows_service::scm::{
                ServiceStatusKind, query_service_process_status,
            };
            let service_name = self.options.service_name.clone();
            let pipe_name = self.options.service_pipe_name.clone();
            let scm_status = query_service_process_status(&service_name);
            let stay_service_attached =
                !matches!(scm_status.kind(), ServiceStatusKind::NotInstalled);
            if stay_service_attached {
                // Service is installed (Running, Starting, Stopped, Stopping) or SCM
                // visibility is restricted: NEVER silently acquire HostLease or open
                // a second NativeClient! Fallback is allowed ONLY when SCM confirms
                // NotInstalled or the user explicitly passes `--standalone`.
                self.backend = ClientBackend::ServiceAttached {
                    service_name: service_name.clone(),
                    pipe_name: pipe_name.clone(),
                    control: None,
                };
                let stream = crate::desktop_stream::Controller::new(&self.base, false);
                {
                    let mut snapshot = self.state.lock().expect("onboarding view state");
                    stream.seed_view(&mut snapshot.desktop_stream);
                    snapshot.runtime_mode = RuntimeMode::ServiceAttached {
                        service_name: service_name.clone(),
                        pipe_connected: false,
                        agent_active: false,
                        agent_session_id: None,
                    };
                }
                self.desktop_stream = Some(stream);
                match scm_status.kind() {
                    ServiceStatusKind::Unknown => {
                        self.mark_service_disconnected(format!(
                            "无法查询后台服务 {service_name} 状态，为避免双实例冲突已保持服务模式（可重试连接或以 --standalone 独立启动）"
                        ));
                        return Ok(());
                    }
                    ServiceStatusKind::Stopped | ServiceStatusKind::Stopping => {
                        self.mark_service_disconnected(format!(
                            "后台服务 {service_name} 已安装但当前未运行，为避免双实例冲突已保持服务模式（可在托盘启动服务，或以 --standalone 独立启动）"
                        ));
                        return Ok(());
                    }
                    _ => {}
                }
                match UserControlClient::connect_named_pipe_with_timeout(
                    &pipe_name,
                    &service_name,
                    Duration::from_secs(3),
                )
                .await
                {
                    Ok(control) => {
                        self.attach_service_control(control);
                        self.refresh().await;
                        return Ok(());
                    }
                    Err(error) => {
                        self.mark_service_disconnected(format!(
                            "后台服务 {service_name} 正在运行，但暂时无法连接控制管道：{error}"
                        ));
                        return Ok(());
                    }
                }
            }
        }

        self.backend = ClientBackend::Standalone;
        self.change(|state| state.runtime_mode = RuntimeMode::Standalone);
        self.init_standalone_subsystems();
        let lease = HostLease::acquire(&self.path)?;
        self.path = lease.directory().to_path_buf();
        self.lease = Some(lease);
        if !self.path.exists() {
            self.change(|state| state.stage = Stage::New);
            return Ok(());
        }
        self.open_saved_standalone().await?;
        self.refresh().await;
        Ok(())
    }

    async fn open_saved_standalone(&mut self) -> Result<(), ClientError> {
        let client = NativeClient::open(&self.path, Ipv4Addr::UNSPECIFIED).await?;
        self.invitation = std::fs::read(self.path.join("client.invitation"))
            .ok()
            .and_then(|bytes| ClientInvitation::decode(&bytes).ok());
        self.set_client(client);
        Ok(())
    }

    async fn standalone_up(&mut self) -> Result<ApiResponse, ApiResponse> {
        if self.client.is_some() {
            return Ok(ApiResponse::Ok);
        }
        if self.pairing.is_some() {
            return Err(lifecycle_error(
                Code::Conflict,
                "finish or cancel pairing first",
            ));
        }
        if self.lease.is_none() || !self.path.exists() {
            return Err(lifecycle_error(
                Code::Unconfigured,
                "initialize or join a node first",
            ));
        }
        let previous = self.state.lock().unwrap().stage.clone();
        self.change(|state| state.stage = Stage::Starting);
        if Box::pin(self.open_saved_standalone()).await.is_err() {
            self.change(|state| state.stage = previous);
            return Err(lifecycle_error(
                Code::Internal,
                "could not reopen the saved node",
            ));
        }
        self.change(|state| {
            state.network_paused = false;
            state.last_error = None;
            state.message.clear();
        });
        Ok(ApiResponse::Ok)
    }

    async fn standalone_down(&mut self) -> Result<ApiResponse, ApiResponse> {
        if self.pairing.is_some() {
            self.cancel_standalone_pair()
                .await
                .map_err(|_| lifecycle_error(Code::Internal, "could not stop pairing"))?;
            return Ok(ApiResponse::Ok);
        }
        let previous = self.state.lock().unwrap().stage.clone();
        if previous == Stage::Down {
            return Ok(ApiResponse::Ok);
        }
        if self.client.is_none() {
            return Err(lifecycle_error(Code::NotRunning, "the node is not running"));
        }
        self.change(|state| state.stage = Stage::Starting);
        let client = self
            .take_standalone_client()
            .expect("checked on the controller loop");
        self.stop_session_work().await;
        let retired = Box::pin(client.retire_runtime()).await;
        self.invitation = None;
        #[cfg(any(windows, test))]
        let seq = self.links.next_seq().await;
        let mut state = self.state.lock().unwrap();
        #[cfg(any(windows, test))]
        self.links.refresh(&mut state.links, seq, None);
        *state = Snapshot {
            stage: Stage::Down,
            network_paused: true,
            #[cfg(any(windows, test))]
            links: std::mem::take(&mut state.links),
            ..Snapshot::default()
        };
        #[cfg(windows)]
        if let Some(stream) = &self.desktop_stream {
            stream.seed_view(&mut state.desktop_stream);
        }
        retired
            .map_err(|_| lifecycle_error(Code::Internal, "could not completely stop the node"))?;
        Ok(ApiResponse::Ok)
    }

    pub(super) async fn perform(&mut self, action: Action) -> Result<(), ClientError> {
        self.poll.invalidate();
        #[cfg(windows)]
        let stream_open = matches!(
            action,
            Action::DesktopStream(crate::desktop_stream::Action::Open(_))
        );
        let result = self.perform_action(action).await;
        #[cfg(windows)]
        if stream_open {
            self.change(|state| state.desktop_stream.complete_open_request());
        }
        result
    }

    pub(super) fn finish_feature(&mut self, completion: FeatureCompletion) {
        match completion {
            FeatureCompletion::Netcheck(result) => {
                self.features.netcheck = None;
                self.change(|state| {
                    state.netcheck = match result {
                        Ok(Ok(report)) => NetcheckState::Ready(report),
                        Ok(Err(error)) => NetcheckState::Failed(error.to_string()),
                        Err(_) => NetcheckState::Failed("网络体检任务已停止。".into()),
                    };
                });
            }
            FeatureCompletion::Secret(result) => {
                self.features.secret = None;
                self.change(|state| {
                    match result {
                        Ok(SecretJobResult::Verification(outcome)) => {
                            state.recovery_verification = Some(outcome);
                        }
                        Ok(SecretJobResult::Backup(result)) => {
                            state.backup_export = match result {
                                Ok(()) => BackupExportState::Saved,
                                Err(error) => BackupExportState::Failed(error.to_string()),
                            };
                        }
                        Err(_) if state.recovery_verification_running => {
                            state.recovery_verification = Some(VerifyRecoveryOutcome {
                                ok: false,
                                network_id: None,
                                message: "恢复卡验证任务已停止。".into(),
                            });
                        }
                        Err(_) => {
                            state.backup_export =
                                BackupExportState::Failed("备份导出任务已停止。".into());
                        }
                    }
                    state.recovery_verification_running = false;
                });
            }
        }
    }

    fn start_netcheck(&mut self) -> Result<(), ClientError> {
        if self.features.netcheck.is_some() {
            return Ok(());
        }
        let control = self.service_control();
        if self.is_service_attached() && control.is_none() {
            self.change(|state| {
                state.netcheck = NetcheckState::Failed("后台服务控制连接尚未就绪。".into());
            });
            return Ok(());
        }
        let client = self.client.clone();
        self.change(|state| state.netcheck = NetcheckState::Running);
        self.features.netcheck = Some(tokio::spawn(async move {
            if let Some(control) = control {
                let response = rpc(control.as_ref(), UserControlRequest::RunNetcheck).await?;
                match response {
                    UserControlResponse::Netcheck(report) => Ok(report),
                    _ => Err("后台服务未返回网络体检结果。".into()),
                }
            } else {
                Ok(host_features::run_host_netcheck(client.as_deref()).await)
            }
        }));
        Ok(())
    }

    fn start_recovery_verification(
        &mut self,
        source: RecoveryCardSource,
        passphrase: Option<RecoveryPassphrase>,
    ) -> Result<(), ClientError> {
        if self.features.secret.is_some() {
            return Err("正在处理另一项备份或恢复操作。".into());
        }
        let control = self.service_control();
        let service_attached = self.is_service_attached();
        self.change(|state| {
            state.recovery_verification_running = true;
            state.recovery_verification = None;
        });
        self.features.secret = Some(tokio::spawn(async move {
            let result = async move {
                let payload = match source {
                    RecoveryCardSource::File(path) => read_recovery_file(path).await?,
                    RecoveryCardSource::Pasted(payload) => payload,
                };
                if !service_attached {
                    return Ok(host_features::verify_host_recovery_card(payload, passphrase).await);
                }
                let control = control.ok_or("后台服务控制连接尚未就绪。")?;
                match rpc(
                    control.as_ref(),
                    UserControlRequest::VerifyRecoveryCard {
                        payload,
                        passphrase,
                    },
                )
                .await
                {
                    Ok(UserControlResponse::RecoveryVerified(outcome)) => Ok(outcome),
                    _ => Err("后台服务未返回恢复卡验证结果。".into()),
                }
            }
            .await;
            SecretJobResult::Verification(result.unwrap_or_else(|error: ClientError| {
                VerifyRecoveryOutcome {
                    ok: false,
                    network_id: None,
                    message: error.to_string(),
                }
            }))
        }));
        Ok(())
    }

    fn start_backup_export(
        &mut self,
        path: PathBuf,
        passphrase: RecoveryPassphrase,
    ) -> Result<(), ClientError> {
        if self.features.secret.is_some() {
            return Err("正在处理另一项备份或恢复操作。".into());
        }
        let control = self.service_control();
        let service_attached = self.is_service_attached();
        let client = self.client.clone();
        self.change(|state| state.backup_export = BackupExportState::Saving);
        self.features.secret = Some(tokio::spawn(async move {
            let result = async move {
                if !service_attached {
                    let client = client.ok_or("节点尚未打开")?;
                    return Ok(host_features::export_host_backup(&client, path, passphrase).await?);
                }
                let control = control.ok_or("后台服务控制连接尚未就绪。")?;
                let request = UserControlRequest::PrepareEncryptedBackup {
                    passphrase: passphrase.clone(),
                };
                let response = rpc(control.as_ref(), request).await?;
                let UserControlResponse::EncryptedBackup { envelope } = response else {
                    return Err("后台服务未返回加密备份。".into());
                };
                // The selected path never enters the request. Verify and
                // publish the exact encrypted bytes in this process only.
                Ok(host_features::save_host_backup(path, envelope, passphrase).await?)
            }
            .await;
            SecretJobResult::Backup(result)
        }));
        Ok(())
    }

    fn clear_one_shot(&self) {
        self.change(clear_one_shot);
    }

    async fn perform_live_feature(
        &mut self,
        request: UserControlRequest,
    ) -> Result<(), ClientError> {
        let response = if self.is_service_attached() {
            rpc(self.backend.require_control()?.as_ref(), request).await?
        } else {
            match request {
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::Clipboard,
                    enabled,
                } => {
                    return self
                        .node_backend()?
                        .clipboard(ClipboardCommand::Enabled(enabled))
                        .await;
                }
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::Clipboard,
                    peer,
                    allowed,
                } => {
                    return self
                        .node_backend()?
                        .clipboard(ClipboardCommand::Access(peer.to_string(), allowed))
                        .await;
                }
                #[cfg(any(windows, test))]
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::Files,
                    enabled,
                } => {
                    let host = self.backend.command_target(self.client.as_deref())?;
                    return self
                        .shares
                        .perform(&host, shares::Action::Receive(enabled))
                        .await;
                }
                #[cfg(any(windows, test))]
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::Files,
                    peer,
                    allowed,
                } => {
                    return self
                        .node_backend()?
                        .files_access(peer.to_string(), allowed)
                        .await;
                }
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::DesktopInput,
                    enabled,
                } => {
                    let client = self.client()?;
                    client.set_desktop_input_enabled(enabled).await?;
                    return Ok(());
                }
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::DesktopInput,
                    peer,
                    allowed,
                } => {
                    return self
                        .client()?
                        .set_desktop_input_permission(peer.to_string().parse()?, allowed)
                        .await;
                }
                #[cfg(windows)]
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::DesktopStream,
                    enabled,
                } => {
                    return self
                        .perform_stream(crate::desktop_stream::Action::HostEnabled(enabled))
                        .await;
                }
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::DesktopStream,
                    peer,
                    allowed,
                } => {
                    let client = self.client()?;
                    client
                        .set_desktop_stream_member_allowed(peer.to_string().parse()?, allowed)
                        .await?;
                    return Ok(());
                }
                request => {
                    let client = self.client.as_ref().ok_or("节点尚未打开")?.clone();
                    Box::pin(host_features::call(client, &self.path, request)).await?
                }
            }
        };
        match response {
            UserControlResponse::Ok => {}
            UserControlResponse::RemoteAcl { snapshot } => {
                self.change(|state| {
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .remote_acl = Some(snapshot)
                });
            }
            UserControlResponse::ForwardStarted { entry } => {
                self.change(|state| {
                    if let Some(forwards) = state
                        .host_features
                        .as_mut()
                        .and_then(|features| features.forward_rules.as_mut())
                    {
                        forwards.retain(|forward| forward.id != entry.id);
                        forwards.push(entry);
                    }
                });
            }
            UserControlResponse::PrecodeCreated {
                id,
                invitation_text,
            } => {
                self.change(|state| {
                    state.one_shot_secret = Some(OneShotSecret::new(
                        OneShotSecretKind::Precode,
                        id,
                        invitation_text,
                    ));
                });
            }
            UserControlResponse::GuestInvitationCreated {
                guest_id,
                invitation_text,
                ..
            } => {
                let id: DigestId = guest_id
                    .parse()
                    .map_err(|_| "后台服务返回了无效的访客标识。")?;
                self.change(|state| {
                    state.one_shot_secret = Some(OneShotSecret::new(
                        OneShotSecretKind::Guest,
                        id,
                        invitation_text,
                    ));
                });
            }
            _ => return Err("后台服务返回了意外的控制响应。".into()),
        }
        Ok(())
    }

    async fn perform_network_lifecycle(&mut self, resume: bool) -> Result<(), ClientError> {
        self.features.cancel_netcheck().await;
        self.change(|state| {
            if state.netcheck == NetcheckState::Running {
                state.netcheck = NetcheckState::Idle;
            }
        });
        if self.is_service_attached() {
            let request = if resume {
                UserControlRequest::ResumeNetwork
            } else {
                UserControlRequest::PauseNetwork
            };
            rpc_ok(self.backend.require_control()?.as_ref(), request).await?;
            // Apply the host's confirmed lifecycle stage through the ordinary
            // snapshot, which also retires stale viewer and link projections.
            return Ok(());
        }
        if !resume && self.pairing.is_some() {
            return Err("请先完成或取消配对。".into());
        }
        let result = if resume {
            self.standalone_up().await
        } else {
            self.standalone_down().await
        };
        match result {
            Ok(ApiResponse::Ok) => Ok(()),
            Err(ApiResponse::Error { message, .. }) => Err(message.into()),
            _ => unreachable!("up and down only return Ok or a coded error"),
        }
    }

    async fn perform_action(&mut self, action: Action) -> Result<(), ClientError> {
        self.change(|state| state.message.clear());
        match action {
            Action::PauseNetwork => self.perform_network_lifecycle(false).await?,
            Action::ResumeNetwork => self.perform_network_lifecycle(true).await?,
            Action::RunNetcheck => self.start_netcheck()?,
            Action::VerifyRecoveryCard { source, passphrase } => {
                self.start_recovery_verification(source, passphrase)?;
            }
            Action::ExportEncryptedBackup { path, passphrase } => {
                self.start_backup_export(path, passphrase)?;
            }
            Action::ClearOneShotSecret => self.clear_one_shot(),
            Action::SetLocalServiceEnabled { service, enabled } => {
                self.perform_live_feature(UserControlRequest::SetLocalServiceEnabled {
                    service,
                    enabled,
                })
                .await?;
            }
            Action::SetLocalServicePeerRule {
                service,
                peer,
                allowed,
            } => {
                self.perform_live_feature(UserControlRequest::SetLocalServicePeerRule {
                    service,
                    peer,
                    allowed,
                })
                .await?;
            }
            Action::QueryRemoteProviderPolicies => {
                self.perform_live_feature(UserControlRequest::QueryRemoteProviderPolicies)
                    .await?;
            }
            Action::SetRemoteProviderPolicy {
                provider,
                service,
                allowed,
            } => {
                self.perform_live_feature(UserControlRequest::SetRemoteProviderPolicy {
                    provider: provider.to_string(),
                    scope: service.as_str().to_owned(),
                    allowed,
                })
                .await?;
            }
            Action::AddServeRule {
                target,
                label,
                allowed_peers,
            } => {
                self.perform_live_feature(UserControlRequest::AddServeRule {
                    target,
                    label,
                    allowed_peers,
                })
                .await?;
            }
            Action::SetServeRuleEnabled { id, enabled } => {
                self.perform_live_feature(UserControlRequest::SetServeRuleEnabled { id, enabled })
                    .await?;
            }
            Action::RemoveServeRule { id } => {
                self.perform_live_feature(UserControlRequest::RemoveServeRule { id })
                    .await?;
            }
            Action::StartForward {
                peer,
                bind_addr,
                target,
                protocol,
            } => {
                self.perform_live_feature(UserControlRequest::StartForward {
                    peer,
                    bind_addr,
                    target,
                    protocol,
                })
                .await?;
            }
            Action::StopForward { id } => {
                self.perform_live_feature(UserControlRequest::StopForward { id })
                    .await?;
            }
            Action::CreatePrecode {
                note,
                ttl_secs,
                max_uses,
            } => {
                self.clear_one_shot();
                self.perform_live_feature(UserControlRequest::CreatePrecode {
                    note,
                    ttl_secs,
                    max_uses,
                })
                .await?;
            }
            Action::RevokePrecode { id } => {
                self.perform_live_feature(UserControlRequest::RevokePrecode { id })
                    .await?;
                self.change(|state| {
                    if state
                        .one_shot_secret
                        .as_ref()
                        .is_some_and(|receipt| receipt.id == id)
                    {
                        clear_one_shot(state);
                    }
                });
            }
            Action::CreateGuest {
                alias,
                service,
                ttl_secs,
            } => {
                self.clear_one_shot();
                let services = vec![service.as_str().to_owned()];
                self.perform_live_feature(UserControlRequest::CreateGuestInvitation {
                    alias,
                    services,
                    ttl_secs,
                })
                .await?;
            }
            Action::RevokeGuest { id } => {
                self.perform_live_feature(UserControlRequest::RevokeGuest {
                    node: id.to_string(),
                })
                .await?;
                self.change(|state| {
                    if state
                        .one_shot_secret
                        .as_ref()
                        .is_some_and(|receipt| receipt.id == id)
                    {
                        clear_one_shot(state);
                    }
                });
            }
            #[cfg(any(windows, test))]
            Action::Quit(done) => {
                let _ = done.send(self.close().await.map_err(|error| error.to_string()));
            }
            #[cfg(windows)]
            Action::ControlBackgroundService(start) => {
                let service_name = self.options.service_name.clone();
                let result = tokio::task::spawn_blocking(move || {
                    miopunch_native_probe::windows_service::scm::trigger_elevated_service_control(
                        &service_name,
                        start,
                    )
                })
                .await
                .map_err(|error| ClientError::from(error.to_string()))?;
                result.map_err(ClientError::from)?;
                self.change(|state| {
                    state.message = if start {
                        "已请求以管理员权限启动后台服务。".into()
                    } else {
                        "已请求以管理员权限停止后台服务。".into()
                    };
                });
            }
            Action::ClipboardEnabled(enabled) => {
                self.node_backend()?
                    .clipboard(ClipboardCommand::Enabled(enabled))
                    .await?;
            }
            Action::ClipboardAccess(peer, allowed) => {
                self.node_backend()?
                    .clipboard(ClipboardCommand::Access(peer, allowed))
                    .await?;
            }
            #[cfg(any(windows, test))]
            Action::DesktopInput(action) => self.node_backend()?.desktop_input(action).await?,
            #[cfg(any(windows, test))]
            Action::Files(shares::Action::Select(paths)) if !self.is_service_attached() => {
                self.client()?;
                self.shares.clear_selection();
                self.start_selection(paths);
            }
            #[cfg(any(windows, test))]
            Action::Files(action) => {
                if matches!(action, shares::Action::Clear(_)) {
                    self.cancel_pending_selection();
                }
                let host = self.backend.command_target(self.client.as_deref())?;
                self.shares.perform(&host, action).await?;
            }
            #[cfg(windows)]
            Action::ExternalShare(selection, done) => {
                if self.state.lock().expect("onboarding view state").stage != Stage::Ready {
                    let message = "请先在 MioCube 完成入网，再分享文件。";
                    let _ = done.send(Err(message.into()));
                    return Err(message.into());
                }
                if self.is_service_attached() {
                    if let Err(error) = self.backend.require_control() {
                        let _ = done.send(Err(error.to_string()));
                        return Err(error);
                    }
                    // Shell-activation copies disappear when we acknowledge the
                    // handoff. Conn #4 opens the path later, once a peer is chosen.
                    if std::env::var_os("LOCALAPPDATA").is_some_and(|local| {
                        let temporary = PathBuf::from(local).join("MioCube").join("ShareSources");
                        selection
                            .paths
                            .iter()
                            .any(|path| path.starts_with(&temporary))
                    }) {
                        let message = "请先将临时分享文件保存到本机，再通过 MioCube 分享。";
                        let _ = done.send(Err(message.into()));
                        return Err(message.into());
                    }
                    self.cancel_pending_selection();
                    // Conn #4 opens the user's sources only after the user
                    // picks a peer and the companion authorizes that share.
                    done.send(Ok(()))
                        .map_err(|_| "系统分享已结束，请重新选择文件。")?;
                    self.shares.set_paths(selection.paths);
                    self.change(|state| {
                        state.external_share += 1;
                        state.last_error = None;
                    });
                    self.refresh().await;
                } else {
                    self.start_external_selection(selection, done);
                }
            }
            #[cfg(any(windows, test))]
            Action::DesktopStream(action) => self.perform_stream(action).await?,
            #[cfg(any(windows, test))]
            Action::StartPing(network, peer) => match &self.backend {
                ClientBackend::Standalone => {
                    let client = self.client.clone().ok_or("节点尚未打开")?;
                    start_native_ping(&mut self.links, client, self.state.clone(), network, peer);
                }
                ClientBackend::ServiceAttached { .. } => {
                    let control = self.backend.require_control()?.clone();
                    start_ipc_ping(&mut self.links, control, self.state.clone(), network, peer);
                }
            },
            #[cfg(any(windows, test))]
            Action::StopPing(network, peer) => self.links.stop_ping(&self.state, network, peer),
            #[cfg(any(windows, test))]
            Action::StartThroughput(network, peer, mode) => {
                let view = self.state.clone();
                match &self.backend {
                    ClientBackend::Standalone => {
                        let client = self.client.clone().ok_or("节点尚未打开")?;
                        let stop_client = client.clone();
                        self.links.start_throughput(
                            view,
                            network,
                            peer,
                            mode,
                            move |_, reporter| async move {
                                Some(
                                    client
                                        .run_link_throughput(peer, mode, move |sample| {
                                            reporter.sample(sample);
                                        })
                                        .await,
                                )
                            },
                            Some(Box::new(move || {
                                stop_client.stop_link_throughput(peer);
                            })),
                        );
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?.clone();
                        self.links.start_throughput(
                            view,
                            network,
                            peer,
                            mode,
                            move |token, reporter| {
                                run_ipc_throughput(control, peer, token, mode, reporter)
                            },
                            None,
                        );
                    }
                }
            }
            #[cfg(any(windows, test))]
            Action::StopThroughput(network, peer) => {
                if self.links.stop_throughput(&self.state, network, peer)
                    && let Some(control) = self.service_control()
                {
                    let _ = rpc_ok(
                        control.as_ref(),
                        UserControlRequest::StopLinkThroughput {
                            peer: peer.to_string(),
                        },
                    )
                    .await;
                }
            }
            #[cfg(any(windows, test))]
            Action::MemberDataRelayEnabled(enabled) => match self.node_backend()? {
                NodeBackend::Standalone(client) => {
                    client.set_member_data_relay_enabled(enabled).await?
                }
                NodeBackend::Service(control) => {
                    rpc_ok(
                        control,
                        UserControlRequest::SetMemberDataRelayEnabled { enabled },
                    )
                    .await?
                }
            },
            Action::ExportRecovery {
                path,
                passphrase,
                receipt,
            } => {
                let result = if passphrase.is_empty() {
                    Err(super::RECOVERY_PASSPHRASE_REQUIRED.into())
                } else {
                    match self.node_backend() {
                        Ok(host) => host.export_recovery(&path, passphrase).await,
                        Err(error) => Err(error),
                    }
                };
                if let Some(receipt) = receipt {
                    // Android owns this staging path once the receipt is received.
                    let saved = result.is_ok();
                    #[cfg(target_os = "android")]
                    if !saved {
                        let _ = std::fs::remove_file(&path);
                    }
                    if receipt
                        .send(result.map_err(|error| error.to_string()))
                        .is_err()
                        && saved
                    {
                        let _ = std::fs::remove_file(path);
                    }
                } else {
                    result?;
                    self.change(|state| state.message = "恢复卡已写入。请确认已妥善保存。".into());
                }
            }
            #[cfg(any(windows, test))]
            Action::ExportDiagnosticLog { path, receipt } => {
                let result = match self.node_backend() {
                    Ok(host) => host.export_diagnostic_log(path).await,
                    Err(error) => Err(error),
                };
                let _ = receipt.send(result.map_err(|error| error.to_string()));
            }
            Action::Create(name) => {
                let alias = optional_alias(&name)?;
                match &self.backend {
                    ClientBackend::Standalone => {
                        self.create_standalone(alias.as_ref()).await?;
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        self.change(|state| state.stage = Stage::Starting);
                        rpc_ok(
                            control.as_ref(),
                            UserControlRequest::CreateTeam {
                                alias: alias_text(alias, name),
                            },
                        )
                        .await?;
                    }
                }
            }
            Action::Join {
                invitation,
                alias: name,
                precode,
            } => {
                let alias = optional_alias(&name)?;
                let text = invitation.trim();
                let decode = || {
                    let invitation = ClientInvitation::decode(text.as_bytes())
                        .map_err(|_| "邀请无效，请检查完整链接或二维码")?;
                    if precode && !invitation.precode_bytes().is_ok_and(|code| code.is_some()) {
                        return Err("此邀请链接不含免审批入网码。");
                    }
                    Ok(invitation)
                };
                match &self.backend {
                    ClientBackend::Standalone => {
                        let invitation = decode()?;
                        if let Some(pairing) = self.pairing.take() {
                            pairing.close().await?;
                        }
                        self.join_standalone(invitation, alias.as_ref()).await?;
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        if precode {
                            decode()?;
                        }
                        let control = self.backend.require_control()?;
                        self.change(|state| {
                            state.stage = Stage::Starting;
                            state.code.clear();
                        });
                        rpc_ok(
                            control.as_ref(),
                            UserControlRequest::JoinTeam {
                                invitation_text: text.to_owned(),
                                alias: alias_text(alias, name),
                            },
                        )
                        .await?;
                    }
                }
                self.change(|state| state.stage = Stage::Contacting);
            }
            Action::Pair(name) => {
                let alias = optional_alias(&name)?;
                if !self.is_service_attached() {
                    self.pair_standalone(alias).await?;
                    return Ok(());
                }
                let code = rpc_code(
                    self.backend.require_control()?.as_ref(),
                    UserControlRequest::StartPairing {
                        alias: alias_text(alias, name),
                    },
                )
                .await?;
                self.change(|state| {
                    state.code = code;
                    state.stage = Stage::Pairing;
                });
            }
            Action::CancelPair => {
                match &self.backend {
                    ClientBackend::Standalone => {
                        return self.cancel_standalone_pair().await;
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        rpc_ok(
                            self.backend.require_control()?.as_ref(),
                            UserControlRequest::CancelPairing,
                        )
                        .await?;
                    }
                }
                self.change(|state| {
                    state.code.clear();
                    state.stage = Stage::New;
                });
            }
            Action::Retry => match &self.backend {
                ClientBackend::Standalone => {
                    let invitation = self.invitation.as_ref().ok_or("找不到原邀请")?;
                    self.client()?.new_manual_attempt(invitation).await?;
                }
                ClientBackend::ServiceAttached { control: None, .. } => {
                    self.try_reconnect_service().await
                }
                ClientBackend::ServiceAttached {
                    control: Some(control),
                    ..
                } => {
                    rpc_ok(control.as_ref(), UserControlRequest::RetryAdmission).await?;
                }
            },
            Action::Invite => {
                let code = match self.node_backend()? {
                    NodeBackend::Standalone(client) => client.invitation().await?.text()?,
                    NodeBackend::Service(control) => {
                        rpc_code(control, UserControlRequest::CreateInvitation).await?
                    }
                };
                self.change(|state| state.code = code);
            }
            Action::RecoverySaved => match self.node_backend()? {
                NodeBackend::Standalone(client) => {
                    client.acknowledge_recovery_saved().await?;
                }
                NodeBackend::Service(control) => {
                    rpc_ok(control, UserControlRequest::AcknowledgeRecoverySaved).await?;
                }
            },
            Action::Deliver(text) => {
                match self.node_backend()? {
                    NodeBackend::Standalone(client) => {
                        let pairing = PairingInfo::decode(text.trim().as_bytes())
                            .map_err(|_| "配对信息无效，请扫描新设备显示的二维码")?;
                        client
                            .deliver_invitation(&pairing, &client.invitation().await?)
                            .await?;
                    }
                    NodeBackend::Service(control) => {
                        rpc_ok(
                            control,
                            UserControlRequest::DeliverInvitation {
                                pairing_text: text.trim().to_owned(),
                            },
                        )
                        .await?;
                    }
                }
                self.change(|state| state.message = "已把邀请发给该设备，等待加入申请。".into());
            }
            Action::Decide(applicant, id, approve) => {
                match self.node_backend()? {
                    NodeBackend::Standalone(client) => {
                        let request = client
                            .requests()
                            .await?
                            .into_iter()
                            .find(|request| {
                                request.applicant.to_string() == applicant
                                    && request_id(request) == id
                            })
                            .ok_or("这条加入申请已处理")?;
                        if approve {
                            client.approve(&request).await?;
                        } else {
                            client.reject(&request).await?;
                        }
                    }
                    NodeBackend::Service(control) => {
                        rpc_ok(
                            control,
                            UserControlRequest::DecideAdmission {
                                applicant,
                                request_id: id,
                                approve,
                            },
                        )
                        .await?;
                    }
                }
                self.change(|state| {
                    state.message = if approve {
                        "已批准。等待对方保存入网资料。".into()
                    } else {
                        "已拒绝这次加入申请。".into()
                    }
                });
            }
            Action::Manage(id, action) => {
                match self.node_backend()? {
                    NodeBackend::Standalone(client) => {
                        manage_standalone_device(client, action, &id).await?;
                    }
                    NodeBackend::Service(control) => {
                        rpc_ok(
                            control,
                            UserControlRequest::ManageDevice { target: id, action },
                        )
                        .await?;
                    }
                }
                self.change(|state| state.message = "已保存这次设备权限变更。".into());
            }
            Action::SaveAlias(name) => {
                match self.node_backend()? {
                    NodeBackend::Standalone(client) => {
                        client.set_device_display_name(&name).await?;
                    }
                    NodeBackend::Service(control) => {
                        rpc_ok(control, UserControlRequest::SaveDeviceAlias { alias: name })
                            .await?;
                    }
                }
                self.change(|state| state.message = "已保存设备别名。".into());
            }
            Action::UseSystemName => {
                match self.node_backend()? {
                    NodeBackend::Standalone(client) => {
                        client
                            .use_system_device_name()
                            .await
                            .map_err(|error| format!("无法使用机器名。{error}"))?;
                    }
                    NodeBackend::Service(control) => {
                        rpc_ok(control, UserControlRequest::UseSystemDeviceName).await?;
                    }
                }
                self.change(|state| state.message = "已切换为机器名。".into());
            }
        }
        Ok(())
    }

    #[cfg(any(windows, test))]
    async fn perform_stream(
        &mut self,
        action: crate::desktop_stream::Action,
    ) -> Result<(), ClientError> {
        use crate::desktop_stream::Action;
        use miocube_types::desktop_stream::ViewerPrefsPatch;

        let host_mute = match &action {
            Action::UpdatePrefs(ViewerPrefsPatch::HostMuteEnabled(enabled)) => Some(*enabled),
            _ => None,
        };
        let result = self.apply_stream_action(action).await;
        if let Some(enabled) = host_mute {
            self.change(|state| {
                state
                    .desktop_stream
                    .complete_host_mute(result.is_ok().then_some(enabled));
            });
        }
        result
    }

    #[cfg(windows)]
    async fn apply_stream_action(
        &mut self,
        action: crate::desktop_stream::Action,
    ) -> Result<(), ClientError> {
        use crate::desktop_stream::{Action, ViewerRoute};

        let host = self.backend.command_target(self.client.as_deref())?;
        let Some(stream) = self.desktop_stream.as_mut() else {
            return Ok(());
        };
        stream.reap().await;
        let result = async {
            if let NodeBackend::Service(control) = &host
                && let Some(request) = stream_host_request(&action)
            {
                return rpc_ok(*control, request).await;
            }
            match action {
                Action::HostEnabled(enabled) => {
                    let NodeBackend::Standalone(client) = host else {
                        unreachable!()
                    };
                    stream.set_local_host_enabled(client, enabled).await?;
                }
                Action::Access(peer, allowed) => {
                    let NodeBackend::Standalone(client) = host else {
                        unreachable!()
                    };
                    client
                        .set_desktop_stream_member_allowed(peer.parse()?, allowed)
                        .await?;
                }
                Action::Open(peer) => {
                    let route = match &self.backend {
                        ClientBackend::Standalone => {
                            ViewerRoute::Native(self.client.as_ref().expect("checked node").clone())
                        }
                        ClientBackend::ServiceAttached {
                            pipe_name,
                            service_name,
                            ..
                        } => ViewerRoute::Pipe {
                            pipe_name: pipe_name.clone(),
                            service_name: service_name.clone(),
                        },
                    };
                    stream.open(route, peer)?;
                }
                Action::UpdatePrefs(patch) => stream.save_prefs(patch)?,
                Action::SendCtrlAltDel => stream.send_ctrl_alt_del(),
                Action::Close => stream.close().await,
            }
            Ok(())
        }
        .await;
        stream.record_action_result(&result);
        result
    }

    #[cfg(all(test, not(windows)))]
    async fn apply_stream_action(
        &mut self,
        action: crate::desktop_stream::Action,
    ) -> Result<(), ClientError> {
        // Non-Windows tests can exercise host commands over a duplex control pipe.
        if self.is_service_attached()
            && let Some(request) = stream_host_request(&action)
        {
            rpc_ok(self.backend.require_control()?.as_ref(), request).await?;
        }
        Ok(())
    }

    #[cfg(any(windows, test))]
    fn cancel_pending_selection(&mut self) {
        self.selection_seq = self.selection_seq.wrapping_add(1);
        if let Some(flag) = &self.selection_active {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
        if let Some(superseded) = self.selection_pending.take() {
            #[cfg(windows)]
            if let Some(tx) = superseded.external {
                let _ = tx.send(Err("系统分享已被新选择替换，请重新确认。".into()));
            }
            #[cfg(not(windows))]
            let _ = superseded;
        }
    }

    #[cfg(any(windows, test))]
    fn enqueue_selection(&mut self, mut pending: PendingSelection) {
        self.cancel_pending_selection();
        pending.id = self.selection_seq;
        if self.selection_active.is_some() {
            // Serialize blocking scans so repeated selections cannot accumulate
            // concurrent spawn_blocking threads or open file handles.
            self.selection_pending = Some(pending);
        } else {
            self.spawn_selection(pending);
        }
    }

    #[cfg(any(windows, test))]
    fn spawn_selection(&mut self, pending: PendingSelection) {
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.selection_active = Some(Arc::clone(&cancel));
        let tx = self.selection_tx.clone();
        self.selection_task = Some(tokio::spawn(async move {
            #[cfg(windows)]
            let (result, external) = match pending.external {
                Some(done) => (
                    FileController::open_external_selection_cancellable(pending.paths, cancel)
                        .await,
                    Some(done),
                ),
                None => (
                    OwnedFileSelection::open_cancellable(pending.paths, cancel)
                        .await
                        .map_err(ClientError::from),
                    None,
                ),
            };
            #[cfg(not(windows))]
            let result = OwnedFileSelection::open_cancellable(pending.paths, cancel)
                .await
                .map_err(ClientError::from);
            let _ = tx.send(SelectionDone {
                id: pending.id,
                result,
                #[cfg(windows)]
                external,
            });
        }));
    }

    #[cfg(any(windows, test))]
    fn start_selection(&mut self, paths: Vec<PathBuf>) {
        self.enqueue_selection(PendingSelection {
            id: 0,
            paths,
            #[cfg(windows)]
            external: None,
        });
    }

    #[cfg(windows)]
    fn start_external_selection(
        &mut self,
        selection: crate::windows_share::IncomingSelection,
        done: std::sync::mpsc::Sender<Result<(), String>>,
    ) {
        self.enqueue_selection(PendingSelection {
            id: 0,
            paths: selection.paths,
            external: Some(done),
        });
    }

    #[cfg(any(windows, test))]
    pub(super) async fn finish_selection(&mut self, done: SelectionDone) {
        self.selection_active = None;
        self.selection_task = None;
        if !self.closed
            && let Some(next) = self.selection_pending.take()
        {
            self.spawn_selection(next);
        }
        if self.closed || done.id != self.selection_seq {
            #[cfg(windows)]
            if let Some(tx) = done.external {
                let _ = tx.send(Err("系统分享已结束，请重新选择文件。".into()));
            }
            return;
        }
        #[cfg(windows)]
        if let Some(external) = done.external {
            match self.shares.commit_external_selection(done.result, external) {
                Ok(()) => {
                    self.change(|state| {
                        state.external_share += 1;
                        state.last_error = None;
                    });
                }
                Err(error) => {
                    self.change(|state| {
                        let recorded = diagnostics::record_error(error.to_string());
                        state.message = recorded
                            .as_ref()
                            .map(|entry| entry.text.clone())
                            .unwrap_or_default();
                        state.last_error = recorded;
                    });
                }
            }
            self.refresh().await;
            return;
        }
        match done.result {
            Ok(files) => {
                self.shares.set_selection(files);
                self.change(|state| {
                    state.last_error = None;
                });
            }
            Err(error) => {
                self.change(|state| {
                    let recorded = diagnostics::record_error(error.to_string());
                    state.message = recorded
                        .as_ref()
                        .map(|entry| entry.text.clone())
                        .unwrap_or_default();
                    state.last_error = recorded;
                });
            }
        }
        self.refresh().await;
    }

    async fn try_reconnect_service(&mut self) {
        #[cfg(windows)]
        {
            let (service_name, pipe_name) = match &self.backend {
                ClientBackend::ServiceAttached {
                    service_name,
                    pipe_name,
                    ..
                } => (service_name.clone(), pipe_name.clone()),
                ClientBackend::Standalone => return,
            };
            if let Ok(control) = UserControlClient::connect_named_pipe_with_timeout(
                &pipe_name,
                &service_name,
                Duration::from_millis(600),
            )
            .await
            {
                self.attach_service_control(control);
                self.change(|state| {
                    state.message.clear();
                    state.last_error = None;
                });
            }
        }
    }

    async fn stop_session_work(&mut self) {
        self.features.cancel_netcheck().await;
        self.features.cancel_secret().await;
        self.clear_one_shot();
        #[cfg(any(windows, test))]
        self.cancel_pending_selection();
        #[cfg(windows)]
        if let Some(stream) = self.desktop_stream.as_mut() {
            stream.close().await;
        }
        #[cfg(any(windows, test))]
        self.links.stop_probes().await;
        if let Some(sync) = self.sync_job.take() {
            sync.abort();
            let _ = sync.await;
        }
        #[cfg(any(windows, test))]
        self.shares.clear_selection();
    }

    fn take_standalone_client(&mut self) -> Option<Arc<NativeClient>> {
        #[cfg(any(windows, test))]
        if let Some(host) = &self.standalone_host {
            host.unpublish();
        }
        #[cfg(windows)]
        {
            self.active_client.lock().unwrap().client = std::sync::Weak::new();
        }
        self.client.take()
    }

    #[cfg(any(windows, test))]
    async fn close(&mut self) -> Result<(), ClientError> {
        self.poll = SnapshotPoll::default();
        if let Some(control) = self.service_control() {
            control.disconnect();
        }
        self.stop_session_work().await;
        if let ClientBackend::ServiceAttached { control, .. } = &mut self.backend {
            // Detach UI companion only — Session 0 background service keeps running!
            control.take();
            #[cfg(windows)]
            {
                self.active_client.lock().unwrap().control = None;
            }
            self.closed = true;
            return Ok(());
        }
        if let Some(pairing) = self.pairing.take() {
            pairing.close().await?;
        }
        if let Some(client) = self.take_standalone_client() {
            if self.standalone_host.is_some() {
                client.retire_runtime().await?;
            } else {
                Arc::try_unwrap(client)
                    .map_err(|_| "节点仍在使用中")?
                    .close()
                    .await?;
            }
        }
        self.links.finish_log();
        self.closed = true;
        Ok(())
    }

    fn require_new(&self) -> Result<(), ClientError> {
        if self.lease.is_none() {
            return Err("节点尚未打开".into());
        }
        if self.client.is_some() || self.path.exists() {
            return Err("这份实验数据已经有一个网络节点".into());
        }
        Ok(())
    }

    async fn create_standalone(&mut self, alias: Option<&DeviceAlias>) -> Result<(), ClientError> {
        self.require_new()?;
        if self.pairing.is_some() {
            return Err("请先完成或取消配对".into());
        }
        self.change(|state| state.stage = Stage::Starting);
        let result = NativeClient::create_named(&self.path, Ipv4Addr::UNSPECIFIED, alias).await;
        self.install(result)
    }

    async fn join_standalone(
        &mut self,
        invitation: ClientInvitation,
        alias: Option<&DeviceAlias>,
    ) -> Result<(), ClientError> {
        self.require_new()?;
        self.change(|state| {
            state.stage = Stage::Starting;
            state.code.clear();
        });
        let result =
            NativeClient::join_named(&self.path, &invitation, Ipv4Addr::UNSPECIFIED, alias).await;
        self.install(result)?;
        self.invitation = Some(invitation);
        Ok(())
    }

    async fn pair_standalone(&mut self, alias: Option<DeviceAlias>) -> Result<String, ClientError> {
        self.require_new()?;
        if let Some(pairing) = &self.pairing {
            return Ok(pairing.information().text()?);
        }
        let pairing = NativePairing::start_named(
            &self.path,
            Ipv4Addr::UNSPECIFIED,
            Default::default(),
            alias,
        )
        .await?;
        let code = pairing.information().text()?;
        self.pairing = Some(pairing);
        self.change(|state| {
            state.code = code.clone();
            state.stage = Stage::Pairing;
        });
        Ok(code)
    }

    async fn cancel_standalone_pair(&mut self) -> Result<(), ClientError> {
        if let Some(pairing) = self.pairing.take() {
            let result = pairing.close().await;
            #[cfg(any(windows, test))]
            let saved = self.standalone_host.is_some() && self.path.exists();
            #[cfg(not(any(windows, test)))]
            let saved = false;
            self.change(|state| {
                state.code.clear();
                state.stage = if saved { Stage::Down } else { Stage::New };
                state.network_paused = saved;
            });
            result?;
        }
        Ok(())
    }

    fn install(&mut self, result: Result<NativeClient, ClientError>) -> Result<(), ClientError> {
        match result {
            Ok(client) => {
                self.set_client(client);
                Ok(())
            }
            Err(error) => {
                self.change(|state| state.stage = Stage::New);
                Err(error)
            }
        }
    }

    fn client(&self) -> Result<&NativeClient, ClientError> {
        self.client.as_deref().ok_or_else(|| "节点尚未打开".into())
    }

    pub(super) async fn advance(&mut self) {
        if self.is_service_attached() {
            if self.service_control().is_none() {
                self.try_reconnect_service().await;
            }
            return;
        }
        if let Some(pairing) = self.pairing.as_ref()
            && pairing.received().await
        {
            let pairing = self.pairing.take().expect("pairing checked");
            let result = async {
                let invitation = pairing.invitation().await?;
                let client = pairing.join(Ipv4Addr::UNSPECIFIED).await?;
                self.set_client(client);
                self.invitation = Some(invitation);
                Ok::<_, ClientError>(())
            }
            .await;
            self.change(|state| {
                state.code.clear();
                state.stage = if result.is_ok() {
                    Stage::Contacting
                } else {
                    Stage::New
                };
                match result {
                    Ok(()) => {
                        state.last_error = None;
                    }
                    Err(error) => {
                        let recorded = diagnostics::record_error(error.to_string());
                        state.message = recorded
                            .as_ref()
                            .map(|entry| entry.text.clone())
                            .unwrap_or_default();
                        state.last_error = recorded;
                    }
                }
            });
        }
        let Some(client) = &self.client else { return };
        let status = client.status().await;
        if status.membership_ended || status.manual_rejected {
            return;
        }
        #[cfg(windows)]
        if status.admission == AdmissionStage::Complete
            && status.recovery_saved
            && status.replacement_ready
        {
            if !client.desktop_input_status().capable || self.desktop_input_error {
                self.desktop_input_error = client.install_desktop_input().await.is_err();
            }
            if let Some(stream) = self.desktop_stream.as_mut() {
                stream.restore_host(client).await;
            }
        }
        if let Some(invitation) = &self.invitation {
            if status.admission == AdmissionStage::Complete {
                if self.sync_job.is_none() {
                    let client = client.clone();
                    let contact = invitation.address().clone();
                    self.sync_job = Some(tokio::spawn(async move {
                        let mut refresh = tokio::time::interval(Duration::from_secs(8));
                        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        loop {
                            refresh.tick().await;
                            if client.status().await.membership_ended {
                                break;
                            }
                            let _ = tokio::time::timeout(
                                Duration::from_secs(12),
                                client.sync_services(contact.clone()),
                            )
                            .await;
                        }
                    }));
                }
            } else {
                let result = client.request_admission(invitation).await;
                self.change(|state| {
                    state.message = if result.is_ok() {
                        String::new()
                    } else {
                        "正在重新联系邀请设备…".into()
                    };
                });
            }
        }
        #[cfg(any(windows, test))]
        self.advance_standalone_guest().await;
    }

    #[cfg(windows)]
    pub(super) async fn refresh_stream(&mut self) {
        if self.is_service_attached() {
            self.start_poll().await;
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let (ready, previous) = {
            let state = self.state.lock().expect("onboarding view state");
            (state.stage == Stage::Ready, state.desktop_stream.clone())
        };
        let Some(stream_ctrl) = self.desktop_stream.as_mut() else {
            return;
        };
        if !ready {
            stream_ctrl.close().await;
            return;
        }
        let host = client.desktop_stream_status();
        let host_issue_at = host.last_issue_at;
        let host = stream_host_status(host, stream_ctrl.local_host_mute_enabled());
        let stream = stream_ctrl
            .snapshot(Some(host), host_issue_at, &previous)
            .await;
        let mut input = read_desktop_input(client, true, self.desktop_input_error);
        self.change(|state| {
            input.sync_error_from(&state.desktop_input);
            state.desktop_input = input;
            state.desktop_stream = stream;
        });
    }

    pub(super) async fn refresh(&mut self) {
        if self.is_service_attached() {
            self.start_poll().await;
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let status = client.status().await;
        #[cfg(any(windows, test))]
        let guest_stage = self.standalone_guest_stage(&client).await;
        let stage = stage_from_status(
            status.recovery_saved,
            status.membership_ended,
            status.manual_rejected,
            status.admission,
            status.admission_attempt.map(|attempt| attempt.progress),
        );
        #[cfg(any(windows, test))]
        let stage = guest_stage.unwrap_or(stage);
        let devices: Vec<_> = status
            .node
            .members
            .iter()
            .map(|(key, role)| Device {
                id: key.to_string(),
                display_name: status.member_display_names.get(key).cloned(),
                own: *key == status.node.node_id,
                administrator: miopunch_native_probe::protocol_types::member_access(role.clone())
                    == MemberAccess::manage(),
            })
            .collect();
        let administrator = devices
            .iter()
            .any(|device| device.own && device.administrator);
        let requests = if administrator && stage == Stage::Ready {
            client
                .requests_with_display_names()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(request, display_name)| PendingRequest {
                    applicant: request.applicant.to_string(),
                    id: request_id(&request),
                    display_name,
                })
                .collect()
        } else {
            Vec::new()
        };
        let clipboard = if stage == Stage::Ready {
            read_clipboard(&client, &devices)
                .await
                .ok()
                .map(crate::clipboard::Panel::from_snapshot)
        } else {
            None
        };
        let host_features = if stage == Stage::Ready {
            Some(host_features::read_host_features(&client, &self.path, true, cfg!(windows)).await)
        } else {
            None
        };
        let holds_genesis = self.path.join("genesis.credential").is_file();
        #[cfg(any(windows, test))]
        let mut files = if stage == Stage::Ready {
            self.shares.read(&client, &devices).await
        } else {
            Default::default()
        };
        #[cfg(any(windows, test))]
        let (links_seq, links) = if stage == Stage::Ready {
            let sequence = self.links.sequence();
            let mut seq = sequence.lock().await;
            let links = client.member_links().await;
            *seq += 1;
            (*seq, Some(links))
        } else {
            (self.links.next_seq().await, None)
        };
        let mut state = self.state.lock().expect("onboarding view state");
        state.network_paused = false;
        state.host_features = host_features;
        if stage != Stage::Ready {
            clear_one_shot(&mut state);
        }
        UiSnapshot {
            stage,
            devices,
            requests,
            display_name: status.display_name,
            has_device_alias: status.has_device_alias,
            administrator,
            holds_genesis,
            clipboard,
        }
        .apply(&mut state);
        #[cfg(any(windows, test))]
        {
            files.sync_error_from(&state.files);
            state.files = files;
        }
        #[cfg(windows)]
        {
            let mut desktop_input = read_desktop_input(
                &client,
                state.stage == Stage::Ready,
                self.desktop_input_error,
            );
            desktop_input.sync_error_from(&state.desktop_input);
            state.desktop_input = desktop_input;
        }
        #[cfg(any(windows, test))]
        self.links.refresh(&mut state.links, links_seq, links);
    }

    async fn start_poll(&mut self) {
        if self.poll.request.is_some() {
            return;
        }
        let Some(control) = self.service_control() else {
            return;
        };
        #[cfg(any(windows, test))]
        {
            self.poll.links_seq = self.links.next_seq().await;
        }
        self.poll.stale = false;
        self.poll.request = Some(Box::pin(async move {
            control.call(UserControlRequest::GetUiSnapshot).await
        }));
    }

    pub(super) async fn finish_poll(&mut self, response: SnapshotResponse) {
        self.poll.request = None;
        let stale = self.poll.stale;
        let snapshot = match response {
            Ok(_) | Err(IpcError::Timeout(_)) if stale => {
                self.start_poll().await;
                return;
            }
            Ok(UserControlResponse::UiSnapshot { snapshot }) => snapshot,
            Ok(UserControlResponse::Error { message }) => {
                self.change(|state| {
                    let recorded = diagnostics::record_error(message);
                    state.message = recorded
                        .as_ref()
                        .map(|entry| entry.text.clone())
                        .unwrap_or_default();
                    state.last_error = recorded;
                });
                return;
            }
            Ok(_) => return,
            Err(IpcError::Timeout(detail)) => {
                self.change(|state| {
                    state.last_error = diagnostics::record_error(format!(
                        "后台服务状态刷新超时（连接保持中）：{detail}"
                    ));
                });
                return;
            }
            Err(error) => {
                self.mark_service_disconnected(format!("后台服务控制连接已断开：{error}"));
                return;
            }
        };
        self.apply_service_snapshot(*snapshot).await;
    }

    async fn apply_service_snapshot(&mut self, snapshot: ServiceUiSnapshot) {
        let stage = stage_from_service_dto(snapshot.stage);
        let devices: Vec<Device> = snapshot
            .devices
            .iter()
            .map(|dev| Device {
                id: dev.id.clone(),
                display_name: dev.name.clone(),
                own: dev.current,
                administrator: dev.role == miocube_types::host_ipc::MemberRoleDto::Administrator,
            })
            .collect();
        let requests: Vec<PendingRequest> = snapshot
            .requests
            .iter()
            .map(|req| PendingRequest {
                applicant: req.applicant.clone(),
                id: req.id.clone(),
                display_name: req.name.clone(),
            })
            .collect();
        let clipboard = if stage == Stage::Ready {
            snapshot
                .clipboard
                .as_ref()
                .and_then(|dto| clipboard_from_service(dto, &devices).ok())
                .map(crate::clipboard::Panel::from_snapshot)
        } else {
            None
        };
        #[cfg(any(windows, test))]
        let mut files = if stage == Stage::Ready {
            snapshot
                .files
                .map(|dto| self.shares.snapshot(dto.into()))
                .unwrap_or_default()
        } else {
            Default::default()
        };
        #[cfg(any(windows, test))]
        let links = if stage == Stage::Ready {
            snapshot.links.as_ref().and_then(|dto| {
                miopunch_native_probe::native_client::MemberLinks::try_from(dto.clone()).ok()
            })
        } else {
            None
        };
        #[cfg(windows)]
        let prev_stream = {
            self.state
                .lock()
                .expect("onboarding view state")
                .desktop_stream
                .clone()
        };
        #[cfg(windows)]
        let stream_view = if let Some(stream_ctrl) = self.desktop_stream.as_mut() {
            if stage == Stage::Ready {
                Some(
                    stream_ctrl
                        .snapshot(snapshot.desktop_stream, None, &prev_stream)
                        .await,
                )
            } else {
                stream_ctrl.request_close();
                None
            }
        } else {
            None
        };
        let service_name = if snapshot.runtime.service_name.is_empty() {
            self.options.service_name.clone()
        } else {
            snapshot.runtime.service_name.clone()
        };
        let mut state = self.state.lock().expect("onboarding view state");
        state.runtime_mode = RuntimeMode::ServiceAttached {
            service_name,
            pipe_connected: true,
            agent_active: snapshot.runtime.agent_connected,
            agent_session_id: snapshot.runtime.agent_session_id,
        };
        state.network_paused = snapshot.stage == ServiceNodeStage::Paused;
        state.host_features = snapshot.runtime.features;
        if stage != Stage::Ready {
            clear_one_shot(&mut state);
        }
        apply_service_pairing_code(&mut state, stage.clone(), snapshot.pairing_code);
        state.service_last_error =
            diagnostics::sync_error(state.service_last_error.as_ref(), snapshot.last_error);
        UiSnapshot {
            stage,
            devices,
            requests,
            display_name: snapshot.display_name,
            has_device_alias: snapshot.has_device_alias,
            administrator: snapshot.administrator,
            holds_genesis: snapshot.holds_genesis,
            clipboard,
        }
        .apply(&mut state);
        #[cfg(any(windows, test))]
        {
            files.sync_error_from(&state.files);
            state.files = files;
        }
        #[cfg(any(windows, test))]
        if let Some(dto) = snapshot.desktop_input {
            state.desktop_input.update_status(
                dto.try_into()
                    .map_err(|error| format!("后台服务的键鼠共享布局无效：{error}")),
            );
        }
        #[cfg(windows)]
        if let Some(stream) = stream_view {
            state.desktop_stream = stream;
        }
        #[cfg(all(test, not(windows)))]
        if let Some(dto) = snapshot.desktop_stream {
            state.desktop_stream.apply_host_status(dto);
        }
        #[cfg(any(windows, test))]
        {
            let log = snapshot
                .runtime
                .active_log_path
                .as_deref()
                .and_then(links::log_basename)
                .map(links::LogAccess::Redacted);
            state.links.set_log_status(log, snapshot.runtime.log_error);
            self.links
                .refresh(&mut state.links, self.poll.links_seq, links);
        }
    }
}

fn lifecycle_error(code: Code, message: &'static str) -> ApiResponse {
    ApiResponse::Error {
        code,
        message: message.to_owned(),
    }
}

fn clear_one_shot(state: &mut Snapshot) {
    if let Some(receipt) = state.one_shot_secret.take() {
        drop(receipt.take());
    }
}

async fn manage_standalone_device(
    client: &NativeClient,
    action: miocube_types::device::DeviceAction,
    id: &str,
) -> Result<(), ClientError> {
    let proposal = client.propose_device_operation(action, id.parse()?).await?;
    let operation = proposal["operation"]["id"]
        .as_str()
        .ok_or("缺少操作标识")?
        .parse()?;
    if proposal["requires_genesis"] == false {
        client.execute_device_operation(operation).await?;
    } else {
        client.confirm_device_operation(operation).await?;
    }
    Ok(())
}

#[cfg(windows)]
fn read_desktop_input(
    client: &NativeClient,
    ready: bool,
    error: bool,
) -> crate::desktop_input::ViewState {
    if !ready {
        return crate::desktop_input::ViewState::default();
    }
    crate::desktop_input::ViewState::from_status(
        client.desktop_input_status(),
        error.then(|| "无法启动键鼠共享。".into()),
    )
}

#[cfg(any(windows, test))]
fn stream_host_request(action: &crate::desktop_stream::Action) -> Option<UserControlRequest> {
    use crate::desktop_stream::Action;
    use miocube_types::desktop_stream::ViewerPrefsPatch;

    match action {
        Action::HostEnabled(enabled) => {
            Some(UserControlRequest::SetDesktopStreamHostEnabled { enabled: *enabled })
        }
        Action::Access(peer, allowed) => Some(UserControlRequest::SetDesktopStreamAccess {
            peer: peer.clone(),
            allowed: *allowed,
        }),
        // This is a host preference, never a companion ViewerPrefsStore write.
        Action::UpdatePrefs(ViewerPrefsPatch::HostMuteEnabled(enabled)) => {
            Some(UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled: *enabled })
        }
        _ => None,
    }
}

#[cfg(windows)]
fn stream_host_status(
    host: miopunch_native_probe::desktop_stream::DesktopStreamStatus,
    host_mute_enabled: bool,
) -> miocube_types::host_ipc::DesktopStreamHostStatusDto {
    miocube_types::host_ipc::DesktopStreamHostStatusDto {
        enabled: host.enabled,
        host_ready: host.host_ready,
        allowed: host
            .allowed
            .into_iter()
            .map(|peer| peer.to_string())
            .collect(),
        viewer: host.viewer.map(|peer| peer.to_string()),
        encoder: host.encoder,
        encoder_backend: host.encoder_backend,
        route: host.route,
        audio_state: host.audio_state,
        host_muted: host.host_muted,
        host_mute_enabled,
        last_issue: host.last_issue,
    }
}

fn apply_service_pairing_code(state: &mut Snapshot, stage: Stage, code: Option<String>) {
    if stage == Stage::Pairing {
        state.code = code.unwrap_or_default();
    } else if state.stage == Stage::Pairing {
        state.code.clear();
    }
    state.stage = stage;
}

fn stage_from_service_dto(stage: ServiceNodeStage) -> Stage {
    match stage {
        ServiceNodeStage::New => Stage::New,
        ServiceNodeStage::Starting => Stage::Starting,
        ServiceNodeStage::Pairing => Stage::Pairing,
        ServiceNodeStage::Contacting => Stage::Contacting,
        ServiceNodeStage::WaitingApproval => Stage::AwaitingApproval,
        ServiceNodeStage::Joining => Stage::Saving,
        ServiceNodeStage::Rejected => Stage::Rejected,
        ServiceNodeStage::Left => Stage::Removed,
        ServiceNodeStage::RecoveryRequired => Stage::Recovery,
        ServiceNodeStage::Ready => Stage::Ready,
        ServiceNodeStage::Paused => Stage::Down,
    }
}

pub(crate) fn stage_from_status(
    recovery_saved: bool,
    membership_ended: bool,
    manual_rejected: bool,
    admission: AdmissionStage,
    admission_progress: Option<ApplicationProgress>,
) -> Stage {
    if !recovery_saved {
        Stage::Recovery
    } else if membership_ended {
        Stage::Removed
    } else if manual_rejected {
        Stage::Rejected
    } else if admission == AdmissionStage::Complete {
        Stage::Ready
    } else if matches!(
        admission,
        AdmissionStage::Approved | AdmissionStage::PendingMaterials
    ) {
        Stage::Saving
    } else if admission == AdmissionStage::AwaitingApproval
        && admission_progress == Some(ApplicationProgress::Delivered)
    {
        Stage::AwaitingApproval
    } else {
        Stage::Contacting
    }
}

fn optional_alias(name: &str) -> Result<Option<DeviceAlias>, ClientError> {
    if name.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(DeviceAlias::new(name)?))
}

fn alias_text(alias: Option<DeviceAlias>, name: String) -> Option<String> {
    alias.map(|_| name.trim().to_owned())
}

fn request_id(request: &AdmissionRequest) -> String {
    request
        .request_id
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_types::clipboard::ClipboardCapability;
    use miopunch_native_probe::{
        service_policy::ServiceRule, windows_service::user_bridge::VerifyingKey,
    };

    #[tokio::test]
    async fn file_receive_actions_use_host_control_and_surface_host_errors() {
        use miocube_types::host_ipc::{
            HostControl, HostControlCall, UserControlRequest, UserControlResponse,
        };

        #[derive(Default)]
        struct FakeHost {
            enabled: Mutex<Vec<bool>>,
            access: Mutex<Vec<(String, bool)>>,
        }

        impl HostControl for FakeHost {
            fn call(&self, request: UserControlRequest) -> HostControlCall<'_> {
                let response = match request {
                    UserControlRequest::SetFilesEnabled { enabled } => {
                        self.enabled.lock().unwrap().push(enabled);
                        if enabled {
                            UserControlResponse::Error {
                                message: "folder unavailable".into(),
                            }
                        } else {
                            UserControlResponse::Ok
                        }
                    }
                    UserControlRequest::SetFilesAccess { peer, allowed } => {
                        self.access.lock().unwrap().push((peer, allowed));
                        UserControlResponse::Ok
                    }
                    other => panic!("unexpected host request: {other:?}"),
                };
                Box::pin(async move { Ok(response) })
            }

            fn try_force_release_desktop_input(&self) -> bool {
                panic!("file sharing must not issue an emergency desktop input release")
            }
        }

        let host = FakeHost::default();
        let host_control = NodeBackend::Service(&host);
        let mut controller = FileController::default();
        let error = controller
            .perform(&host_control, shares::Action::Receive(true))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "无法开启文件接收：folder unavailable");
        controller
            .perform(&host_control, shares::Action::Receive(false))
            .await
            .unwrap();
        for allowed in [true, false] {
            controller
                .perform(&host_control, shares::Action::Access("peer".into(), allowed))
                .await
                .unwrap();
        }
        assert_eq!(*host.enabled.lock().unwrap(), [true, false]);
        assert_eq!(
            *host.access.lock().unwrap(),
            [("peer".to_owned(), true), ("peer".to_owned(), false)],
        );
    }

    #[test]
    fn service_file_snapshot_keeps_peer_access_when_receiving_is_off() {
        let dto = miocube_types::host_ipc::ServiceFilesSnapshot {
            targets: Vec::new(),
            receiving: false,
            allowed_peers: vec!["peer".into()],
            receive_folder: None,
            shares: Vec::new(),
            tasks: Vec::new(),
        };
        let files = FileController::default().snapshot(dto.into());
        assert_eq!(files.allowed_peers, vec!["peer".to_owned()]);
    }

    #[test]
    fn service_share_retains_selection_until_host_accepts_it() {
        use miocube_types::host_ipc::{
            HostControl, HostControlCall, UserControlRequest, UserControlResponse,
        };

        struct Host(std::sync::Mutex<std::collections::VecDeque<usize>>);

        impl HostControl for Host {
            fn call(&self, request: UserControlRequest) -> HostControlCall<'_> {
                let UserControlRequest::SubmitFileShare { peer, paths } = request else {
                    panic!("unexpected host request: {request:?}");
                };
                assert_eq!(peer, "peer");
                assert_eq!(
                    paths,
                    [PathBuf::from("first.txt"), PathBuf::from("second.txt")]
                );
                let attempt = self.0.lock().unwrap().pop_front().unwrap();
                Box::pin(async move {
                    match attempt {
                        1 => Err("control pipe disconnected".into()),
                        2 => Ok(UserControlResponse::Error {
                            message: "不能接收文件".into(),
                        }),
                        _ => Ok(UserControlResponse::Ok),
                    }
                })
            }

            fn try_force_release_desktop_input(&self) -> bool {
                false
            }
        }

        let host = Host(std::sync::Mutex::new(std::collections::VecDeque::from([
            1, 2, 3,
        ])));
        let mut controller = FileController::default();
        controller.set_paths(vec!["first.txt".into(), "second.txt".into()]);
        let selected = controller.selection.as_ref().unwrap().0.clone();
        let submit = || shares::Action::Submit {
            selection: selected.id,
            peer: "peer".into(),
        };
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                for expected in ["control pipe disconnected", "不能接收文件"] {
                    assert_eq!(
                        controller
                            .perform(&NodeBackend::Service(&host), submit())
                            .await
                            .unwrap_err()
                            .to_string(),
                        expected
                    );
                    assert!(
                        controller
                            .selection
                            .as_ref()
                            .is_some_and(|(selection, _)| selection == &selected)
                    );
                }
                controller
                    .perform(&NodeBackend::Service(&host), submit())
                    .await
                    .unwrap();
                assert!(controller.selection.is_none());
            });
    }

    #[tokio::test]
    async fn pending_service_snapshot_does_not_delay_worker_quit() {
        let (selection_tx, _selection_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut node = Controller::new(
            PathBuf::new(),
            WorkerOptions::default(),
            Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(windows)]
            ActiveClient::default(),
            selection_tx,
        );
        let (reply, response) = tokio::sync::oneshot::channel::<SnapshotResponse>();
        node.poll.request = Some(Box::pin(async move { response.await.unwrap() }));
        let (done, closed) = tokio::sync::oneshot::channel();
        tokio::select! {
            biased;
            _ = node.poll.wait() => panic!("snapshot should still be pending"),
            action = std::future::ready(Action::Quit(done)) => node.perform(action).await.unwrap(),
        }
        assert!(closed.await.unwrap().is_ok());
        assert!(node.poll.request.is_none());
        assert!(reply.is_closed());
    }

    #[test]
    fn service_pairing_code_clears_on_missing_code_or_transition_to_ready() {
        let mut view = Snapshot::default();
        apply_service_pairing_code(&mut view, Stage::Pairing, Some("pair".into()));
        assert_eq!(view.code, "pair");
        apply_service_pairing_code(&mut view, Stage::Pairing, None);
        assert!(view.code.is_empty());

        apply_service_pairing_code(&mut view, Stage::Pairing, Some("pair".into()));
        apply_service_pairing_code(&mut view, Stage::Ready, None);
        assert!(view.code.is_empty());

        view.code = "invite".into();
        apply_service_pairing_code(&mut view, Stage::Ready, None);
        assert_eq!(view.code, "invite");
    }
    #[tokio::test]
    async fn standalone_recovery_export_encrypts_before_recording_export() {
        use miopunch_native_probe::recovery_card::RecoveryCard;

        let base = std::env::temp_dir().join(format!(
            "miocube-nsh-standalone-recovery-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let client = NativeClient::create_named(base.join("node"), Ipv4Addr::LOCALHOST, None)
            .await
            .unwrap();
        let (selection_tx, _selection_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut node = Controller::new(
            base.clone(),
            WorkerOptions {
                standalone_only: true,
                ..Default::default()
            },
            Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(windows)]
            ActiveClient::default(),
            selection_tx,
        );
        node.set_client(client);
        let path = base.join("card.txt");
        let empty = node
            .perform(Action::ExportRecovery {
                path: path.clone(),
                passphrase: LocalApiSecret::default(),
                receipt: None,
            })
            .await
            .unwrap_err();
        assert_eq!(
            empty.to_string(),
            super::super::RECOVERY_PASSPHRASE_REQUIRED
        );
        assert!(!path.exists());
        assert_eq!(
            node.client().unwrap().status().await.recovery_exported,
            Some(false)
        );

        let passphrase = "standalone card test passphrase";
        node.perform(Action::ExportRecovery {
            path: path.clone(),
            passphrase: passphrase.to_owned().into(),
            receipt: None,
        })
        .await
        .unwrap();
        let card = std::fs::read_to_string(path).unwrap();
        assert!(RecoveryCard::import(&card, None).is_err());
        assert!(RecoveryCard::import_encrypted(&card, passphrase).is_ok());
        assert_eq!(
            node.client().unwrap().status().await.recovery_exported,
            Some(true)
        );

        node.close().await.unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }

    fn fixture() -> (ClipboardStatus, RuleStatus, Vec<Device>) {
        let provider: VerifyingKey =
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
                .parse()
                .unwrap();
        let peer: VerifyingKey = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
            .parse()
            .unwrap();
        let status = ClipboardStatus {
            capability: ClipboardCapability {
                backend: "test".into(),
                read: true,
                write: true,
                reason: None,
                formats: vec!["text/plain".into()],
                max_text_bytes: 4096,
            },
            enabled: true,
            current_formats: vec![],
            announced: 2,
            received: 3,
            installed: 1,
            served: 0,
            body_bytes: 42,
            rendered: 0,
            failed: 0,
            paste_rate_bytes_per_sec: 0,
            paste_active: false,
            last_error: None,
        };
        let policy = RuleStatus {
            provider,
            service: Service::Clipboard,
            revision: None,
            rule: ServiceRule {
                allowed: [peer].into_iter().collect(),
                ..ServiceRule::default()
            },
        };
        let devices = vec![
            Device {
                id: peer.to_string(),
                display_name: Some("permitted peer".into()),
                own: false,
                administrator: false,
            },
            Device {
                id: "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025".into(),
                display_name: Some("other peer".into()),
                own: false,
                administrator: false,
            },
        ];
        (status, policy, devices)
    }

    #[test]
    fn clipboard_views_agree_for_native_and_service_snapshots() {
        let (status, policy, devices) = fixture();
        let service_status = serde_json::json!({"services": [{
            "service": "clipboard", "policy": policy
        }]});
        let native = clipboard_snapshot(
            status.clone(),
            Some(clipboard_policy(&service_status).unwrap()),
            &devices,
        )
        .unwrap();
        let service = clipboard_from_service(
            &ServiceClipboardSnapshot {
                service_status,
                clipboard_status: serde_json::to_value(status).unwrap(),
            },
            &devices,
        )
        .unwrap();
        assert_eq!(
            native.peers,
            vec![
                (devices[0].id.clone(), true),
                (devices[1].id.clone(), false)
            ]
        );
        assert!(
            crate::clipboard::Panel::from_snapshot(native)
                == crate::clipboard::Panel::from_snapshot(service)
        );
    }

    #[test]
    fn common_ui_snapshot_applies_equally_without_overwriting_host_mode() {
        let (status, policy, devices) = fixture();
        let clipboard = clipboard_snapshot(status, Some(policy), &devices).unwrap();
        let panel = crate::clipboard::Panel::from_snapshot(clipboard);
        let apply = |state: &mut super::super::Snapshot| {
            UiSnapshot {
                stage: super::super::Stage::Ready,
                devices: devices.clone(),
                requests: vec![],
                display_name: Some("local".into()),
                has_device_alias: true,
                administrator: true,
                holds_genesis: true,
                clipboard: Some(panel.clone()),
            }
            .apply(state)
        };
        let mut standalone = super::super::Snapshot::default();
        let mut service = super::super::Snapshot {
            runtime_mode: super::super::RuntimeMode::ServiceAttached {
                service_name: "test".into(),
                pipe_connected: true,
                agent_active: true,
                agent_session_id: Some(1),
            },
            ..Default::default()
        };
        apply(&mut standalone);
        apply(&mut service);
        assert!(standalone.runtime_mode == super::super::RuntimeMode::Standalone);
        assert!(service.runtime_mode.is_service_attached());
        service.runtime_mode = super::super::RuntimeMode::Standalone;
        assert!(standalone == service);
    }
}

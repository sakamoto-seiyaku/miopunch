//! Node hosting, transport selection, and the UI-facing command/snapshot boundary.

#[cfg(windows)]
use super::runtime::supervise_companion_siblings;
use super::{
    AclFreshness, Action, BackupExportState, CustomNodeProbeUiState, Device, NetcheckState,
    NetworkAccessPolicy, NetworkPolicySnapshotDto, OneShotSecret, OneShotSecretKind,
    PendingRequest, RecoveryCardSource, RemovedReason, RuntimeMode, Snapshot, Stage,
    VerifyRecoveryOutcome, WorkerOptions, split_url_and_token, virtual_network_key,
};
#[cfg(windows)]
use super::{ActiveClient, Worker};
use crate::diagnostics;
#[cfg(any(windows, target_os = "android", test))]
use crate::links;
#[cfg(any(windows, target_os = "android", test))]
use crate::shares;

#[cfg(target_os = "linux")]
use miocube_native::desktop_stream::DesktopStreamHost;
#[cfg(test)]
use miocube_native::native_client::ClientStatus;
use miocube_native::{
    client_host::HostLease,
    invitation_pairing::PairingInfo,
    local_api::{LocalApiError, host_features, read_recovery_card_file, verify_recovery_card},
    manual_admission::{AdmissionRequest, AdmissionStage},
    native_client::{
        ClientError, ClientInvitation, DeviceAlias, MembershipStage, NativeClient, ViewScope,
    },
    native_pairing::{NativePairing, PairingProfile},
    service_policy::{GuestPhase, RuleStatus, Service},
    windows_service::{
        ipc::IpcError,
        user_bridge::{ControlAckError, UserControlClient},
        user_protocol::{DeviceConfirmation, SessionReply, SessionRequest, membership_stage},
    },
};
#[cfg(any(windows, target_os = "android", test))]
use miocube_native::{
    management_auth::NetworkAnchor,
    native_client::{EndpointId, MemberLinks, MemberPing},
};
#[cfg(any(windows, test))]
use miocube_native::{
    native_client::{LinkThroughputFailure, LinkThroughputResult},
    windows_service::user_bridge::{UserBridgeCancellationToken as StopToken, require_control_ack},
};
#[cfg(any(windows, test))]
use miocube_types::links::LinkThroughputMode;
use miocube_types::{
    DigestId, VerifyingKeyId,
    clipboard::ClipboardStatus,
    host_ipc::{
        AclService, HostControl, LocalApiErrorCode as Code, LocalApiResponse as ApiResponse,
        LocalApiSecret, NetcheckReport, NodeRunId, PrecodeQuery, PrecodeSummary,
        RecoveryPassphrase, ServiceClipboardSnapshot, ServiceNodeStage, ServiceUiSnapshot,
        UserControlRequest, UserControlResponse,
    },
    virtual_network::{VirtualNetworkAclSnapshotDto, VirtualNetworkStatusDto},
};
use std::{
    future::{Future, pending},
    net::Ipv4Addr,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
#[cfg(any(windows, test))]
use tokio::sync::mpsc::UnboundedSender;

#[cfg(any(windows, test))]
mod file_selection;
#[cfg(windows)]
use file_selection::ShareApproval;
#[cfg(any(windows, test))]
pub(crate) use file_selection::{FileController, SelectionDone};

mod service_ipc;
mod standalone_api;

// The production module is Android-only; exercise its lease on Linux too.
#[cfg(all(test, not(target_os = "android")))]
#[path = "../android_stream_host.rs"]
mod android_stream_host;

#[cfg(target_os = "android")]
pub(crate) async fn open_android_notification_viewer(
    peer_id: String,
    label: String,
) -> Result<(), String> {
    let peer = peer_id
        .parse::<EndpointId>()
        .map_err(|_| "设备 ID 无效。")?;
    crate::android_stream_viewer::open_remote_desktop_stream_with_intent(
        peer,
        label,
        miocube_types::desktop_stream::ViewerInputIntent::ViewOnly,
    )
    .await
}

#[cfg(target_os = "android")]
fn android_stream_provider() -> Arc<dyn miocube_native::desktop_stream::DesktopStreamHost> {
    Arc::new(crate::android_stream_host::AndroidDesktopStreamHost)
}

#[cfg(target_os = "android")]
pub(crate) async fn restore_android_stream(client: &NativeClient) {
    let status = client.desktop_stream_status();
    if status.enabled
        && !status.host_ready
        && let Err(error) = client
            .restore_desktop_stream_host(android_stream_provider())
            .await
    {
        eprintln!("恢复 Android 屏幕共享失败：{error}");
    }
}

/// Best-effort default-on Files service after standalone network creation or admission.
/// Returns `true` once handled (already configured or enabled), or `false` when the node
/// is not yet a formal member (e.g. awaiting admission approval) so `advance()` can retry.
async fn try_auto_enable_standalone_files(
    client: &NativeClient,
    data_dir: &std::path::Path,
) -> bool {
    let status = client.status().await;
    if !status.member_ready() {
        return false;
    }
    if client.files_enabled() {
        return true;
    }
    let receive_dir = data_dir.join("received");
    if tokio::fs::create_dir_all(&receive_dir).await.is_ok()
        && client.enable_files(&receive_dir).await.is_ok()
        && let Ok(current) = client.service_rule_status(Service::Files).await
        && !current.rule.members
        && current.rule.allowed.is_empty()
        && current.rule.denied.is_empty()
    {
        let mut rule = current.rule;
        rule.members = true;
        let _ = client
            .set_service_rule(status.node.node_id, Service::Files, current.revision, rule)
            .await;
    }
    true
}

fn standalone_stream_supported() -> bool {
    #[cfg(target_os = "linux")]
    {
        miocube_native::linux_desktop_session::session_kind().can_host_desktop_stream()
    }
    #[cfg(not(target_os = "linux"))]
    {
        cfg!(any(windows, target_os = "android"))
    }
}

#[cfg(target_os = "linux")]
fn linux_stream_provider() -> Result<Arc<dyn DesktopStreamHost>, ClientError> {
    use miocube_native::linux_desktop_stream::LinuxDesktopStreamHost;

    // Only inspect the session environment here. X11 and FFmpeg open on viewer admission.
    if !standalone_stream_supported() {
        return Err("Linux 屏幕共享需要原生 X11 图形会话".into());
    }
    Ok(Arc::new(LinuxDesktopStreamHost::new()?))
}

#[cfg(target_os = "linux")]
async fn set_linux_stream_enabled(client: &NativeClient, enabled: bool) -> Result<(), ClientError> {
    let host = enabled.then(linux_stream_provider).transpose()?;
    client.set_desktop_stream_host_enabled(enabled, host).await
}

#[cfg(target_os = "linux")]
async fn restore_linux_stream(client: &NativeClient) -> Result<(), ClientError> {
    let status = client.desktop_stream_status();
    if status.enabled && !status.host_ready {
        client
            .restore_desktop_stream_host(linux_stream_provider()?)
            .await?;
    }
    Ok(())
}

#[cfg(windows)]
#[derive(Default)]
pub(crate) struct ActiveHandle {
    client: std::sync::Weak<NativeClient>,
    control: Option<Arc<UserControlClient>>,
    input_revision: u64,
    notifications: Option<miocube_native::native_notifications::NotificationBridgeHandle>,
    pub(super) runtime: Option<tokio::runtime::Handle>,
}

#[cfg(windows)]
impl Worker {
    pub(crate) fn force_release_desktop_input(&self) -> Option<crate::desktop_input::ViewState> {
        // Reclaim must not wait behind a layout save or another network action.
        let mut active = self.active_client.lock().unwrap();
        // The close path takes this same lock before consuming the native client.
        if let Some(client) = active.client.upgrade() {
            client.force_release_desktop_input();
            let mut snapshot = self.state.lock().unwrap();
            snapshot
                .desktop_input
                .refresh_status(client.desktop_input_status());
            return Some(snapshot.desktop_input.clone());
        }
        let control = active.control.clone()?;
        let handle = active.runtime.clone()?;
        active.input_revision += 1;
        if !control.try_force_release_desktop_input() {
            let revision = active.input_revision;
            let current = self.active_client.clone();
            let state = self.state.clone();
            handle.spawn(async move {
                let result = control.force_release_desktop_input().await;
                let mut active = current.lock().unwrap();
                if active.input_revision != revision
                    || !active
                        .control
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c, &control))
                {
                    return;
                }
                // Discard any snapshot taken while the fallback was waiting.
                active.input_revision += 1;
                if let Err(error) = result
                    && let Some(error) =
                        diagnostics::record_error(format!("未能确认键鼠已归还：{error}"))
                {
                    let mut state = state.lock().unwrap();
                    state.message = error.text.clone();
                    state.last_error = Some(error);
                    drop(state);
                    super::view_updates().send_replace(());
                }
            });
        }
        // Enqueue is not an acknowledgement. Only the service poll changes ownership.
        Some(self.state.lock().unwrap().desktop_input.clone())
    }
}

const SAVED_APPLY_PENDING: &str =
    "设置已保存，但运行时激活暂未生效。请查看最新状态，无需重复提交。";

fn pending_activation() -> ClientError {
    LocalApiError::new(Code::SavedApplyPending, SAVED_APPLY_PENDING).into()
}

fn permission_denied_message(elevatable: bool) -> &'static str {
    if elevatable {
        "需要管理员授权才能执行此操作，请在系统 UAC 确认框中点击“是”，或以管理员身份运行后重试。"
    } else {
        "当前 Windows 账户尚未获得 MioCube 操作员权限。请联系管理员或运行 miocube set --operator 授权。"
    }
}

async fn rpc(
    control: &dyn HostControl,
    request: UserControlRequest,
) -> Result<UserControlResponse, ClientError> {
    let editing_acl = matches!(request, UserControlRequest::SetRemoteProviderPolicy { .. });
    let precode_page = matches!(request, UserControlRequest::ListPrecodes { .. });
    let guest = matches!(
        request,
        UserControlRequest::CreateGuestInvitation { .. }
            | UserControlRequest::ListGuests
            | UserControlRequest::RevokeGuest { .. }
    );
    #[cfg(feature = "host-runtime")]
    let elevatable =
        miocube_native::windows_service::elevated_control::is_elevatable_request(&request);
    #[cfg(not(feature = "host-runtime"))]
    let elevatable = false;
    #[cfg(all(windows, feature = "host-runtime"))]
    let elevated_retry = if elevatable && control.elevated_service_name().is_some() {
        Some(request.clone())
    } else {
        None
    };

    #[allow(unused_mut)]
    let mut response = control
        .call(request)
        .await
        .map_err(|error| error.to_string())?;

    #[cfg(all(windows, feature = "host-runtime"))]
    if response.local_api_error_code() == Some(Code::PermissionDenied)
        && let (Some(service_name), Some(retry_request)) =
            (control.elevated_service_name(), elevated_retry)
    {
        use miocube_native::windows_service::elevated_control::{
            ElevatedControlError, run_elevated_control_request,
        };
        match run_elevated_control_request(service_name, retry_request).await {
            Ok(elevated_response) => response = elevated_response,
            Err(ElevatedControlError::Cancelled) => {
                return Err(LocalApiError::new(
                    Code::Cancelled,
                    ElevatedControlError::Cancelled.to_string(),
                )
                .into());
            }
            Err(ElevatedControlError::Rejected {
                code: Some(code),
                message,
            }) => {
                response = UserControlResponse::CodedError { code, message };
            }
            Err(ElevatedControlError::Rejected {
                code: None,
                message,
            }) => {
                response = UserControlResponse::Error { message };
            }
            Err(ElevatedControlError::Failed(detail)) => {
                return Err(LocalApiError::new(
                    Code::PermissionDenied,
                    format!("管理员授权未完成：{detail}"),
                )
                .into());
            }
        }
    }

    let api_code = response.local_api_error_code();
    match response {
        UserControlResponse::Error { message } => Err(message.into()),
        UserControlResponse::CodedError { code, message } => match api_code {
            Some(Code::SavedApplyPending) => Err(pending_activation()),
            Some(Code::Conflict) if editing_acl => Err(acl_conflict()),
            Some(Code::PermissionDenied) => Err(LocalApiError::new(
                Code::PermissionDenied,
                permission_denied_message(elevatable),
            )
            .into()),
            Some(kind) if guest || precode_page => Err(LocalApiError::new(kind, message).into()),
            _ => Err(format!("{code}: {message}").into()),
        },
        response => Ok(response),
    }
}

fn parse_wire_error_code(code: &str) -> Option<miocube_types::host_ipc::LocalApiErrorCode> {
    miocube_types::host_ipc::UserControlResponse::CodedError {
        code: code.to_owned(),
        message: String::new(),
    }
    .local_api_error_code()
}

fn acl_conflict() -> ClientError {
    LocalApiError::new(Code::Conflict, "访问规则已变化，请刷新后重新选择。").into()
}

fn guest_error(error: ClientError) -> ClientError {
    if let Some(failure) = error.downcast_ref::<LocalApiError>()
        && let Some(message) = crate::network_v3::guest_error_message(failure.code())
    {
        return LocalApiError::new(failure.code(), message).into();
    }
    // Keep host details, including the grant ID if compensation failed.
    error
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

#[cfg(any(not(target_os = "android"), test))]
async fn service_recovery_identity(
    control: &dyn HostControl,
) -> Result<(String, miocube_types::NetworkId, NodeRunId), ClientError> {
    if let UserControlResponse::UiSnapshot { snapshot } =
        rpc(control, UserControlRequest::GetUiSnapshot).await?
        && let (Some(node), Some(network), Some(run_id)) = (
            snapshot.node_id,
            snapshot.network_anchor,
            snapshot.runtime.run_id,
        )
    {
        return Ok((node, network, run_id));
    }
    Err("无法确认后台服务的恢复卡归属。".into())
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

pub(crate) struct VirtualNetworkRead {
    #[cfg(target_os = "android")]
    pub(crate) wifi_selection: Option<miocube_native::native_client::WifiSelection>,
    pub(crate) provider: Option<VerifyingKeyId>,
    #[cfg(any(target_os = "android", test))]
    pub(crate) runtime: Option<miocube_types::virtual_network::VirtualNetworkRuntimeDto>,
    pub(crate) status: Result<VirtualNetworkStatusDto, ClientError>,
    pub(crate) acl: Result<VirtualNetworkAclSnapshotDto, ClientError>,
}

const VIRTUAL_NETWORK_ENABLED: &str = "已启用虚拟组网。";
const VIRTUAL_NETWORK_DISABLED: &str = "已关闭虚拟组网。";

// “All” in the UI is one selector applied to the peers named at submission.
// Never derive writes or deletions by comparing a fresh ACL with an old snapshot.
async fn apply_peer_rules(
    peers: Vec<VerifyingKeyId>,
    mut apply: impl AsyncFnMut(VerifyingKeyId) -> Result<(), ClientError>,
) -> Result<(), ClientError> {
    let total = peers.len();
    for (index, peer) in peers.into_iter().enumerate() {
        if let Err(error) = apply(peer).await {
            if total > 1 && LocalApiError::is_saved_apply_pending(error.as_ref()) {
                let saved = index + 1;
                return Err(LocalApiError::new(
                    Code::SavedApplyPending,
                    format!(
                        "已保存 {saved}/{total} 条规则，第 {saved} 条尚未生效。请查看最新状态。"
                    ),
                )
                .into());
            }
            return Err(if index == 0 {
                error
            } else {
                format!("已更新 {index} 条规则，后续规则未能保存：{error}").into()
            });
        }
    }
    Ok(())
}

impl NodeBackend<'_> {
    async fn read_virtual_network(&self, provider: Option<VerifyingKeyId>) -> VirtualNetworkRead {
        #[cfg(not(target_os = "android"))]
        let (status, acl) = match self {
            Self::Standalone(client) => tokio::join!(
                standalone_api::virtual_network_status(client),
                standalone_api::virtual_network_acl(client, provider)
            ),
            Self::Service(control) => tokio::join!(
                service_ipc::virtual_network_status(*control),
                service_ipc::virtual_network_acl(*control, provider)
            ),
        };
        #[cfg(target_os = "android")]
        let (status, wifi_selection, acl) = match self {
            Self::Standalone(client) => {
                let ((status, selection), acl) = tokio::join!(
                    client.android_subnet_inventory(),
                    standalone_api::virtual_network_acl(client, provider)
                );
                (Ok(status), selection, acl)
            }
            Self::Service(control) => (
                service_ipc::virtual_network_status(*control).await,
                None,
                service_ipc::virtual_network_acl(*control, provider).await,
            ),
        };
        VirtualNetworkRead {
            #[cfg(target_os = "android")]
            wifi_selection,
            #[cfg(target_os = "android")]
            runtime: match self {
                Self::Standalone(client) => Some(client.android_virtual_network_runtime()),
                Self::Service(_) => None,
            },
            #[cfg(all(test, not(target_os = "android")))]
            runtime: None,
            provider,
            status,
            acl,
        }
    }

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

#[cfg(any(windows, target_os = "android", test))]
impl NodeBackend<'_> {
    async fn files_access(&self, peer: String, allowed: bool) -> Result<(), ClientError> {
        match self {
            Self::Standalone(client) => {
                Box::pin(client.set_local_service_peer_rule(Service::Files, peer.parse()?, allowed))
                    .await
            }
            Self::Service(control) => {
                rpc_ok(
                    *control,
                    UserControlRequest::SetFilesAccess { peer, allowed },
                )
                .await
            }
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) async fn desktop_input(
        &self,
        action: crate::desktop_input::Action,
    ) -> Result<(), ClientError> {
        let release = matches!(action, crate::desktop_input::Action::ForceRelease);
        match self {
            Self::Standalone(client) => Box::pin(action.run(client)).await,
            Self::Service(control) => Box::pin(action.run_via_service(*control)).await,
        }
        .map_err(|error| {
            if release {
                format!("未能确认键鼠已归还：{error}").into()
            } else {
                crate::desktop_input::settings_error(&error).into()
            }
        })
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
        use miocube_types::host_ipc::{
            LocalApiErrorCode as Code, PlacementDto, UserControlRequest, UserControlResponse,
        };
        let map_coded = |code: String, message: String| -> ClientError {
            match parse_wire_error_code(&code) {
                Some(Code::PermissionDenied) => {
                    LocalApiError::new(Code::PermissionDenied, permission_denied_message(false))
                        .into()
                }
                Some(kind) => LocalApiError::new(kind, message).into(),
                None => format!("{code}: {message}").into(),
            }
        };
        match self {
            Self::Enable(enabled) => {
                match client
                    .call(UserControlRequest::SetDesktopInputEnabled { enabled })
                    .await
                    .map_err(|e| ClientError::from(e.to_string()))?
                {
                    UserControlResponse::Ok => Ok(()),
                    UserControlResponse::Error { message } => Err(message.into()),
                    UserControlResponse::CodedError { code, message } => {
                        Err(map_coded(code, message))
                    }
                    _ => Err("后台服务返回了意外的键鼠响应".into()),
                }
            }
            Self::ForceRelease => {
                let response = client
                    .call(UserControlRequest::ForceReleaseDesktopInput)
                    .await?;
                match response {
                    UserControlResponse::CodedError { code, message } => {
                        Err(map_coded(code, message))
                    }
                    other => {
                        require_control_ack(other)?;
                        Ok(())
                    }
                }
            }
            Self::Arrange { peer, edge, offset } => {
                match client
                    .call(UserControlRequest::ArrangeDesktopInput { peer, edge, offset })
                    .await
                    .map_err(|e| ClientError::from(e.to_string()))?
                {
                    UserControlResponse::Ok => Ok(()),
                    UserControlResponse::Error { message } => Err(message.into()),
                    UserControlResponse::CodedError { code, message } => {
                        Err(map_coded(code, message))
                    }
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
                    UserControlResponse::CodedError { code, message } => {
                        Err(map_coded(code, message))
                    }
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
                let result: Result<miocube_native::desktop_input::DesktopLayoutVersion, String> =
                    match rpc {
                        Ok(UserControlResponse::LayoutVersion { version: (rev, vk) }) => vk
                            .parse()
                            .map(|parsed| (rev, parsed))
                            .map_err(|err: _| format!("invalid layout version key: {err}")),
                        Ok(UserControlResponse::Error { message }) => Err(message),
                        Ok(UserControlResponse::CodedError { code, message }) => {
                            Err(map_coded(code, message).to_string())
                        }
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

pub(super) fn membership_rows(
    devices: &[miocube_types::host_ipc::ServiceDeviceDto],
    requests: &[miocube_types::host_ipc::ServiceJoinRequestDto],
) -> (Vec<Device>, Vec<PendingRequest>) {
    let devices = devices
        .iter()
        .map(|dev| Device {
            id: dev.id.clone(),
            display_name: dev.name.clone(),
            own: dev.current,
            administrator: dev.role == miocube_types::host_ipc::MemberRoleDto::Administrator,
        })
        .collect();
    let requests = requests
        .iter()
        .map(|req| PendingRequest {
            applicant: req.applicant.clone(),
            id: req.id.clone(),
            display_name: req.name.clone(),
        })
        .collect();
    (devices, requests)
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
        Some(client.service_rule_status(Service::Clipboard).await?)
    } else {
        None
    };
    clipboard_snapshot(status, policy, devices)
}

pub(crate) fn clipboard_from_service(
    snapshot: &ServiceClipboardSnapshot,
    devices: &[Device],
) -> Result<ClipboardSnapshot, ClientError> {
    let status = snapshot.clipboard_status.clone();
    let mut peers = Vec::new();
    if status.capability.read && status.capability.write {
        let allowed: std::collections::BTreeSet<_> =
            snapshot.allowed_peers.iter().copied().collect();
        for device in devices.iter().filter(|device| !device.own) {
            let key = virtual_network_key(&device.id)?;
            peers.push((device.id.clone(), allowed.contains(&key)));
        }
    }
    Ok(ClipboardSnapshot { status, peers })
}

pub(crate) async fn set_clipboard_access(
    client: &NativeClient,
    peer: &str,
    allowed: bool,
) -> Result<(), ClientError> {
    client
        .set_local_service_peer_rule(Service::Clipboard, peer.parse()?, allowed)
        .await
}

#[cfg(any(windows, test))]
impl FileController {
    pub(crate) async fn perform(
        &mut self,
        host: &NodeBackend<'_>,
        action: shares::Action,
    ) -> Result<(), ClientError> {
        use shares::Action;
        match action {
            Action::Select(paths) => self.select_ui(host, paths),
            Action::Clear(id) => {
                self.clear(id);
                Ok(())
            }
            Action::Submit { selection, peer } => self.submit(host, selection, peer).await,
            action => perform_file_command(host, action).await,
        }
    }

    async fn read(&mut self, client: &NativeClient, devices: &[Device]) -> shares::Snapshot {
        self.snapshot(read_file_inventory(client, devices).await)
    }
}

#[cfg(any(windows, target_os = "android", test))]
async fn perform_file_command(
    host: &NodeBackend<'_>,
    action: shares::Action,
) -> Result<(), ClientError> {
    use shares::Action;
    match action {
        #[cfg(any(not(target_os = "android"), test))]
        Action::Select(_) | Action::Clear(_) | Action::Submit { .. } => {
            unreachable!("file selection commands are handled by FileController")
        }
        #[cfg(any(not(target_os = "android"), test))]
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
        #[cfg(not(target_os = "android"))]
        Action::CancelShare(group) => match host {
            NodeBackend::Standalone(client) => client.cancel_file_share(group).map(|_| ()),
            NodeBackend::Service(control) => {
                rpc_ok(*control, UserControlRequest::CancelFileShare { group }).await
            }
        },
        #[cfg(any(not(target_os = "android"), test))]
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
        #[cfg(any(not(target_os = "android"), test))]
        Action::Access(peer, allowed) => host.files_access(peer, allowed).await,
        #[cfg(any(not(target_os = "android"), test))]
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
                let _approval = if let Some(path) = &source {
                    use miocube_native::windows_service::collab_files::CompanionFileDataClient;
                    let response = rpc(*control, UserControlRequest::GetUiSnapshot).await?;
                    let UserControlResponse::UiSnapshot { snapshot } = response else {
                        return Err("后台服务返回了意外的文件任务响应".into());
                    };
                    let peer = snapshot
                        .files
                        .and_then(|files| files.tasks.into_iter().find(|file| file.id == task))
                        .map(|file| file.peer)
                        .ok_or("后台服务找不到要继续的文件任务")?;
                    let approval = ShareApproval::default();
                    CompanionFileDataClient::authorize_windows_companion_share_paths_async(
                        peer,
                        vec![path.clone()],
                        approval.0.clone(),
                    )
                    .await?;
                    Some(approval)
                } else {
                    None
                };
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

#[cfg(any(windows, target_os = "android", test))]
async fn read_file_inventory(client: &NativeClient, devices: &[Device]) -> shares::Inventory {
    let allowed_peers = client
        .service_rule_status(Service::Files)
        .await
        .ok()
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
    shares::Inventory {
        targets: client
            .file_targets()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|peer| peer.to_string())
            .collect(),
        receiving: client.files_enabled(),
        allowed_peers,
        #[cfg(not(target_os = "android"))]
        receive_folder: Some(
            client
                .file_receive_folder()
                .map_err(|error| error.to_string()),
        ),
        #[cfg(target_os = "android")]
        receive_folder: None,
        shares: client.file_shares(),
        tasks: client.file_tasks(),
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

#[cfg(any(windows, target_os = "android", test))]
struct ServicePing {
    control: Arc<UserControlClient>,
    run_id: NodeRunId,
    peer: EndpointId,
    token: u64,
}

#[cfg(any(windows, target_os = "android", test))]
impl ServicePing {
    fn request(
        &self,
        action: miocube_native::windows_service::user_protocol::PingAction,
    ) -> SessionRequest {
        SessionRequest::Ping {
            run_id: self.run_id,
            peer: miocube_native::protocol_types::node_id(self.peer),
            token: self.token,
            action,
        }
    }

    async fn observe(
        &self,
        start: bool,
    ) -> Result<Option<(MemberPing, u64, Option<MemberLinks>)>, ClientError> {
        use miocube_native::windows_service::user_protocol::PingAction;
        let action = if start {
            PingAction::Start
        } else {
            PingAction::Latest
        };
        match self.control.session(self.request(action)).await? {
            SessionReply::Ping {
                run_id,
                token,
                latest,
            } if run_id == self.run_id && token == self.token => {
                let Some(reading) = latest else {
                    return Ok(None);
                };
                let ping = MemberPing::try_from(reading.ping)?;
                let links = MemberLinks::try_from(reading.links)?;
                Ok(Some((ping, reading.sample, Some(links))))
            }
            _ => Err("后台服务返回了其他场次的 Ping 响应。".into()),
        }
    }
}

#[cfg(any(windows, target_os = "android", test))]
impl Drop for ServicePing {
    fn drop(&mut self) {
        use miocube_native::windows_service::user_protocol::PingAction;
        let stop = self.request(PingAction::Stop);
        let control = self.control.clone();
        tokio::spawn(async move {
            let _ = control.session(stop).await;
        });
    }
}

#[cfg(any(windows, target_os = "android", test))]
fn start_ipc_ping(
    links: &mut links::Controller,
    control: Arc<UserControlClient>,
    view: Arc<Mutex<super::Snapshot>>,
    network: NetworkAnchor,
    peer: EndpointId,
    run_id: NodeRunId,
) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);

    // Allocate only after the links controller admits this peer. The closure
    // owns the Stop guard even between samples, and abort drops it at once.
    let mut session = None;
    let scope = view.lock().unwrap().scope;
    links.start_ping_with(
        view.clone(),
        network,
        peer,
        Duration::from_secs(1),
        move || {
            let mut start = session.is_none();
            let session = session
                .get_or_insert_with(|| {
                    Arc::new(ServicePing {
                        control: control.clone(),
                        run_id,
                        peer,
                        token: NEXT.fetch_add(1, Ordering::Relaxed),
                    })
                })
                .clone();
            let view = view.clone();
            async move {
                loop {
                    match session.observe(start).await {
                        Ok(Some(reading)) => return reading,
                        Ok(None) => start = false,
                        Err(error) => {
                            // Only the service schedules probes. A timed-out Start
                            // can be observed again with the same idempotent token.
                            let mut state = view.lock().unwrap();
                            if state.scope == scope {
                                state.links.ping_control_error(peer, error.to_string());
                                super::view_updates().send_replace(());
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(if start { 1000 } else { 250 })).await;
                }
            }
        },
    );
}

#[cfg(any(windows, target_os = "android", test))]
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
pub(crate) fn start_ipc_throughput(
    links: &mut links::Controller,
    control: Arc<UserControlClient>,
    view: Arc<Mutex<Snapshot>>,
    network: NetworkAnchor,
    peer: EndpointId,
    mode: LinkThroughputMode,
) {
    links.start_throughput(view, network, peer, mode, move |token, reporter| {
        let stop = StopToken::new();
        let run = run_ipc_throughput(control, peer, token, mode, reporter, stop.clone());
        Ok((stop, run))
    });
}

#[cfg(any(windows, test))]
async fn run_ipc_throughput(
    control: Arc<UserControlClient>,
    peer: EndpointId,
    token: u64,
    mode: LinkThroughputMode,
    reporter: links::ThroughputReporter,
    stop: StopToken,
) -> Option<LinkThroughputResult> {
    use miocube_types::host_ipc::UserControlEvent;
    let peer = peer.to_string();
    let mut events = control.subscribe_throughput(&peer, token).ok()?;
    match control
        .call(UserControlRequest::StartLinkThroughput {
            token,
            peer: peer.clone(),
            mode,
        })
        .await
    {
        Ok(UserControlResponse::Ok) => {}
        Ok(UserControlResponse::CodedError { code, .. }) if code == "busy" => {
            return Some(LinkThroughputResult::failed(
                mode,
                LinkThroughputFailure::Busy,
            ));
        }
        Ok(_) => {
            return Some(LinkThroughputResult::failed(
                mode,
                LinkThroughputFailure::NotConnected,
            ));
        }
        Err(_) => {
            // Admission is uncertain after a lost reply. Close the owner so
            // an admitted worker cannot continue without its waiter.
            control.disconnect();
            return None;
        }
    }

    // Latch even a Stop requested before the first poll, but never let its
    // RPC overtake Start. The terminal event can precede either RPC reply.
    let send_stop = async {
        stop.cancelled().await;
        control
            .call(UserControlRequest::StopLinkThroughput { token, peer })
            .await
    };
    tokio::pin!(send_stop);
    let mut sent = false;
    loop {
        tokio::select! {
            result = &mut send_stop, if !sent => {
                sent = true;
                if !matches!(result, Ok(UserControlResponse::Ok)) {
                    control.disconnect();
                }
            }
            event = events.recv() => match event? {
                UserControlEvent::ThroughputSample { sample, .. } => {
                    if !reporter.sample(sample.into()) {
                        stop.cancel();
                    }
                }
                UserControlEvent::ThroughputFinished { result, .. } => return Some(result.into()),
            }
        }
    }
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

#[derive(Clone, PartialEq)]
struct ServiceIdentity {
    run: Option<NodeRunId>,
    node: Option<String>,
    network: Option<miocube_types::NetworkId>,
    ready: bool,
    tier: Option<miocube_types::host_ipc::LocalApiAccessTier>,
    administrator: bool,
}

impl ServiceIdentity {
    fn observed(snapshot: &ServiceUiSnapshot) -> Self {
        Self {
            run: snapshot.runtime.run_id,
            node: snapshot.node_id.clone(),
            network: snapshot.network_anchor,
            ready: snapshot.stage == ServiceNodeStage::Ready,
            tier: snapshot.runtime.caller_access_tier,
            administrator: snapshot.administrator,
        }
    }

    fn continues(&self, next: &Self) -> bool {
        self == next && (!self.ready || self.run.is_some())
    }
}

fn standalone_run_id() -> NodeRunId {
    #[cfg(windows)]
    {
        NodeRunId(
            windows::core::GUID::new()
                .expect("node run GUID")
                .to_u128()
                .to_le_bytes(),
        )
    }
    #[cfg(not(windows))]
    {
        // These hosts expose the run only to in-process inventory readers.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NodeRunId(u128::from(NEXT.fetch_add(1, Ordering::Relaxed)).to_le_bytes())
    }
}

pub(super) type SnapshotResponse =
    Result<(UserControlResponse, Option<VirtualNetworkRead>, Option<u64>), IpcError>;

async fn sampled_snapshot(
    control: &UserControlClient,
) -> Result<(UserControlResponse, Option<u64>), IpcError> {
    match control.session(SessionRequest::Snapshot).await {
        Ok(SessionReply::Snapshot { snapshot, sample }) => {
            Ok((UserControlResponse::UiSnapshot { snapshot }, sample))
        }
        Ok(_) => Err(IpcError::ProtocolViolation(
            "expected sampled snapshot".into(),
        )),
        Err(ControlAckError::Ipc(error)) => Err(error),
        // The duplex Control fixture has no ServiceNodeHost and no links.
        #[cfg(test)]
        Err(ControlAckError::Rejected { code, .. }) if code == "unsupported" => {
            Ok((control.call(UserControlRequest::GetUiSnapshot).await?, None))
        }
        Err(error) => Ok((
            UserControlResponse::Error {
                message: error.to_string(),
            },
            None,
        )),
    }
}

#[derive(Default)]
pub(super) struct SnapshotPoll {
    request: Option<Pin<Box<dyn Future<Output = SnapshotResponse> + Send>>>,
    stale: bool,
    #[cfg(windows)]
    input_revision: u64,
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

enum FeatureResult {
    Precodes(Result<Vec<PrecodeSummary>, ClientError>),
    Netcheck(Result<NetcheckReport, ClientError>),
    Verification(VerifyRecoveryOutcome),
    Backup(Result<(), ClientError>),
}

pub(super) struct FeatureCompletion {
    ticket: super::Ticket,
    result: FeatureResult,
}

struct FeatureTask {
    ticket: super::Ticket,
    task: tokio::task::JoinHandle<FeatureResult>,
    stopped: fn() -> FeatureResult,
}

impl FeatureTask {
    fn spawn(
        ticket: super::Ticket,
        stopped: fn() -> FeatureResult,
        work: impl Future<Output = FeatureResult> + Send + 'static,
    ) -> Self {
        Self {
            ticket,
            task: tokio::spawn(work),
            stopped,
        }
    }

    async fn wait(slot: &mut Option<Self>) -> FeatureCompletion {
        let Some(job) = slot else {
            return pending().await;
        };
        let result = (&mut job.task).await.unwrap_or_else(|_| (job.stopped)());
        let ticket = job.ticket;
        // Consume only the handle we just polled. Publication may follow a
        // host reattachment and must never clear a replacement's slot.
        *slot = None;
        FeatureCompletion { ticket, result }
    }
}

#[derive(Default)]
pub(super) struct FeatureJobs {
    netcheck: Option<FeatureTask>,
    secret: Option<FeatureTask>,
    precodes: Option<FeatureTask>,
    next_inventory: Option<tokio::time::Instant>,
}

impl FeatureJobs {
    pub(super) async fn wait(&mut self) -> FeatureCompletion {
        tokio::select! {
            result = FeatureTask::wait(&mut self.netcheck) => result,
            result = FeatureTask::wait(&mut self.secret) => result,
            result = FeatureTask::wait(&mut self.precodes) => result,
        }
    }

    fn abort(&self) {
        for job in [&self.netcheck, &self.secret, &self.precodes]
            .into_iter()
            .flatten()
        {
            job.task.abort();
        }
    }

    // Only session teardown needs to wait for native client references to drop.
    pub(super) async fn cancel_and_join(mut self) {
        self.abort();
        for job in [
            self.netcheck.take(),
            self.secret.take(),
            self.precodes.take(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = job.task.await;
        }
    }
}

impl Drop for FeatureJobs {
    fn drop(&mut self) {
        self.abort();
    }
}

async fn read_precodes(
    host: JobHost,
    run_id: NodeRunId,
) -> Result<Vec<PrecodeSummary>, ClientError> {
    let mut query = PrecodeQuery {
        run_id,
        cursor: None,
    };
    let mut rows = Vec::new();
    loop {
        let page = match &host {
            JobHost::Standalone(client, _) => {
                host_features::list_precodes(client, run_id, query).await?
            }
            JobHost::Service(control) => {
                match rpc(control.as_ref(), UserControlRequest::ListPrecodes { query }).await? {
                    UserControlResponse::Precodes { page } => page,
                    _ => return Err("后台服务未返回预授权码清单。".into()),
                }
            }
        };
        if page.run_id != run_id
            || query
                .cursor
                .is_some_and(|cursor| cursor.revision != page.revision)
        {
            return Err(LocalApiError::new(Code::Conflict, "预授权码清单已变化。").into());
        }
        let next = page.next_query();
        if next.is_some()
            && (page.entries.is_empty()
                || page.next_offset != Some(rows.len() + page.entries.len()))
        {
            return Err("预授权码清单分页无效。".into());
        }
        rows.extend(page.entries);
        let Some(next) = next else { return Ok(rows) };
        query = next;
    }
}

enum JobHost {
    Standalone(Arc<NativeClient>, PathBuf),
    Service(Arc<UserControlClient>),
}

impl JobHost {
    fn target(&self) -> NodeBackend<'_> {
        match self {
            Self::Standalone(client, _) => NodeBackend::Standalone(client),
            Self::Service(control) => NodeBackend::Service(control.as_ref()),
        }
    }

    async fn device(
        &self,
        run_id: NodeRunId,
        action: DeviceConfirmation,
    ) -> Result<serde_json::Value, ClientError> {
        use miocube_native::protocol_types::endpoint_id;

        match self {
            Self::Service(control) => {
                use miocube_native::windows_service::user_bridge::ControlAckError;
                use miocube_types::host_ipc::LocalApiErrorCode as Code;
                let session_request = SessionRequest::Device { run_id, action };
                let reply = match control.session(session_request.clone()).await {
                    Ok(reply) => reply,
                    Err(err) => {
                        let is_denied = matches!(
                            &err,
                            ControlAckError::Rejected { code, .. }
                                if parse_wire_error_code(code) == Some(Code::PermissionDenied)
                        );
                        if !is_denied {
                            return Err(err.into());
                        }
                        #[cfg(all(windows, feature = "host-runtime"))]
                        {
                            use miocube_native::windows_service::elevated_control::{
                                ElevatedControlError, run_elevated_session_request,
                            };
                            match run_elevated_session_request(
                                control.service_name(),
                                session_request,
                            )
                            .await
                            {
                                Ok(reply) => reply,
                                Err(ElevatedControlError::Cancelled) => {
                                    return Err(LocalApiError::new(
                                        Code::Cancelled,
                                        ElevatedControlError::Cancelled.to_string(),
                                    )
                                    .into());
                                }
                                Err(ElevatedControlError::Rejected {
                                    code: Some(code),
                                    message,
                                }) => {
                                    return Err(ControlAckError::Rejected { code, message }.into());
                                }
                                Err(ElevatedControlError::Rejected {
                                    code: None,
                                    message,
                                }) => {
                                    return Err(ControlAckError::Failed(message).into());
                                }
                                Err(ElevatedControlError::Failed(detail)) => {
                                    return Err(LocalApiError::new(
                                        Code::PermissionDenied,
                                        format!("管理员授权未完成：{detail}"),
                                    )
                                    .into());
                                }
                            }
                        }
                        #[cfg(not(all(windows, feature = "host-runtime")))]
                        {
                            return Err(LocalApiError::new(
                                Code::PermissionDenied,
                                permission_denied_message(true),
                            )
                            .into());
                        }
                    }
                };
                match reply {
                    SessionReply::Device {
                        run_id: current,
                        view,
                    } if current == run_id => Ok(view),
                    _ => Err("节点已变化，请刷新待确认操作。".into()),
                }
            }
            Self::Standalone(client, _) => match action {
                DeviceConfirmation::List => client.device_operations().await,
                DeviceConfirmation::Confirm { operation } => {
                    client
                        .confirm_device_operation(operation.to_string().parse()?)
                        .await
                }
                DeviceConfirmation::Request { operation, peer } => {
                    client
                        .request_device_confirmation(
                            operation.to_string().parse()?,
                            endpoint_id(peer)?.into(),
                        )
                        .await
                }
                DeviceConfirmation::Collect { operation, peer } => {
                    client
                        .collect_device_result(
                            operation.to_string().parse()?,
                            endpoint_id(peer)?.into(),
                        )
                        .await
                }
            },
        }
    }

    async fn run(self, action: Action) -> JobResult {
        let request = match action {
            Action::SetLocalServiceEnabled { service, enabled } => {
                UserControlRequest::SetLocalServiceEnabled { service, enabled }
            }
            Action::SetLocalServicePeerRule {
                service,
                peer,
                allowed,
            } => UserControlRequest::SetLocalServicePeerRule {
                service,
                peer,
                allowed,
            },
            Action::QueryRemoteProviderPolicies => UserControlRequest::QueryRemoteProviderPolicies,
            Action::SetRemoteProviderPolicy {
                provider,
                service,
                target,
                allowed,
                expected_revision,
            } => UserControlRequest::SetRemoteProviderPolicy {
                provider: provider.to_string(),
                scope: service.as_str().to_owned(),
                target,
                allowed,
                expected_revision,
            },
            Action::AddServeRule {
                target,
                label,
                allowed_peers,
            } => UserControlRequest::AddServeRule {
                target,
                label,
                allowed_peers,
            },
            Action::SetServeRuleEnabled { id, enabled } => {
                UserControlRequest::SetServeRuleEnabled { id, enabled }
            }
            Action::RemoveServeRule { id } => UserControlRequest::RemoveServeRule { id },
            Action::StartForward {
                peer,
                bind_addr,
                target,
                protocol,
            } => UserControlRequest::StartForward {
                peer,
                bind_addr,
                target,
                protocol,
            },
            Action::StopForward { id } => UserControlRequest::StopForward { id },
            Action::ListTerminalWorkspaces { peer } => {
                let result = self.list_terminal_workspaces(&peer).await;
                return Ok(JobOutcome::TerminalWorkspaces { peer, result });
            }
            Action::EndTerminalWorkspace { peer, workspace } => {
                let result = self.end_terminal_workspace(&peer, workspace).await;
                return Ok(JobOutcome::TerminalWorkspaces { peer, result });
            }
            Action::CreateTerminalWorkspace { peer, workspace } => {
                let result = self.create_terminal_workspace(&peer, workspace).await;
                return Ok(JobOutcome::TerminalWorkspaceCreated { peer, result });
            }
            Action::LoadTerminalEnvironments => UserControlRequest::TerminalEnvironments,
            Action::ConfigureTerminalProvider {
                directory,
                distribution,
                enabled,
            } => UserControlRequest::ConfigureTerminalProvider {
                directory,
                distribution,
                enabled,
            },
            Action::ConfigureWebOrigins {
                origins,
                trust_roots_pem,
            } => UserControlRequest::ConfigureWebOrigins {
                origins,
                trust_roots_pem,
            },
            Action::OpenWebProxy { peer, url } => UserControlRequest::OpenWebProxy { peer, url },
            Action::CloseWebProxy { id } => {
                let closed = self.close_web_proxy(&id).await?;
                return Ok(JobOutcome::WebProxyClosed { id, closed });
            }
            #[cfg(any(windows, test))]
            action @ Action::DesktopStream(_) => {
                return Ok(JobOutcome::Stream(self.run_service(action).await));
            }
            action => {
                self.run_service(action).await?;
                return Ok(JobOutcome::Live(UserControlResponse::Ok));
            }
        };
        self.live(request).await.map(JobOutcome::Live)
    }

    async fn run_service(self, action: Action) -> Result<(), ClientError> {
        match action {
            Action::ClipboardEnabled(enabled) => {
                self.target()
                    .clipboard(ClipboardCommand::Enabled(enabled))
                    .await?
            }
            Action::ClipboardAccess(peer, allowed) => {
                self.target()
                    .clipboard(ClipboardCommand::Access(peer, allowed))
                    .await?
            }
            #[cfg(any(windows, test))]
            Action::DesktopInput(action) => self.target().desktop_input(action).await?,
            #[cfg(any(windows, target_os = "android", test))]
            Action::Files(action) => perform_file_command(&self.target(), action).await?,
            #[cfg(any(windows, target_os = "android", test))]
            Action::MemberDataRelayEnabled(enabled) => match self.target() {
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
            #[cfg(any(windows, test))]
            Action::DesktopStream(action) => match self.target() {
                NodeBackend::Service(control) => {
                    rpc_ok(control, stream_host_request(&action).unwrap()).await?;
                }
                NodeBackend::Standalone(client) => match action {
                    crate::desktop_stream::Action::Access(peer, allowed) => {
                        client
                            .set_desktop_stream_member_allowed(peer.parse()?, allowed)
                            .await?;
                    }
                    crate::desktop_stream::Action::DisconnectViewer => {
                        client.disconnect_desktop_stream_viewer();
                    }
                    _ => unreachable!("capture setup stays with the controller"),
                },
            },
            _ => unreachable!("exclusive command dispatched as an object job"),
        }
        Ok(())
    }

    async fn live(self, request: UserControlRequest) -> Result<UserControlResponse, ClientError> {
        match self {
            Self::Service(control) => return rpc(control.as_ref(), request).await,
            Self::Standalone(client, path) => {
                let host = NodeBackend::Standalone(&client);
                match request {
                    UserControlRequest::SetLocalServiceEnabled {
                        service: AclService::Notifications,
                        enabled,
                    } => standalone_api::set_notifications(&client, enabled).await?,
                    UserControlRequest::SetLocalServicePeerRule {
                        service: AclService::Notifications,
                        peer,
                        allowed,
                    } => {
                        client
                            .set_local_service_peer_rule(
                                Service::Notifications,
                                peer.to_string().parse()?,
                                allowed,
                            )
                            .await?;
                    }
                    UserControlRequest::SetLocalServiceEnabled {
                        service: AclService::Clipboard,
                        enabled,
                    } => {
                        host.clipboard(ClipboardCommand::Enabled(enabled)).await?;
                    }
                    UserControlRequest::SetLocalServicePeerRule {
                        service: AclService::Clipboard,
                        peer,
                        allowed,
                    } => {
                        host.clipboard(ClipboardCommand::Access(peer.to_string(), allowed))
                            .await?;
                    }
                    #[cfg(all(not(target_os = "android"), any(windows, test)))]
                    UserControlRequest::SetLocalServiceEnabled {
                        service: AclService::Files,
                        enabled,
                    } => {
                        perform_file_command(&host, shares::Action::Receive(enabled)).await?;
                    }
                    #[cfg(any(windows, target_os = "android", test))]
                    UserControlRequest::SetLocalServicePeerRule {
                        service: AclService::Files,
                        peer,
                        allowed,
                    } => {
                        host.files_access(peer.to_string(), allowed).await?;
                    }
                    UserControlRequest::SetLocalServiceEnabled {
                        service: AclService::DesktopInput,
                        enabled,
                    } => {
                        client.set_desktop_input_enabled(enabled).await?;
                    }
                    #[cfg(target_os = "linux")]
                    UserControlRequest::SetLocalServiceEnabled {
                        service: AclService::DesktopStream,
                        enabled,
                    } => {
                        set_linux_stream_enabled(&client, enabled).await?;
                    }
                    #[cfg(target_os = "android")]
                    UserControlRequest::SetLocalServiceEnabled {
                        service: AclService::DesktopStream,
                        enabled,
                    } => {
                        client
                            .set_desktop_stream_host_enabled(
                                enabled,
                                enabled.then(android_stream_provider),
                            )
                            .await?;
                    }
                    UserControlRequest::SetLocalServicePeerRule {
                        service: AclService::DesktopInput,
                        peer,
                        allowed,
                    } => {
                        client
                            .set_desktop_input_permission(peer.to_string().parse()?, allowed)
                            .await?;
                    }
                    UserControlRequest::SetLocalServicePeerRule {
                        service: AclService::DesktopStream,
                        peer,
                        allowed,
                    } => {
                        client
                            .set_desktop_stream_member_allowed(peer.to_string().parse()?, allowed)
                            .await?;
                    }
                    UserControlRequest::TerminalEnvironments => {
                        let environments = client.terminal_environments_dto().await?;
                        return Ok(UserControlResponse::TerminalEnvironments { environments });
                    }
                    UserControlRequest::ConfigureTerminalProvider {
                        directory,
                        distribution,
                        enabled,
                    } => {
                        let config = client
                            .configure_terminal_provider(directory, distribution, enabled)
                            .await?;
                        return Ok(UserControlResponse::TerminalProviderConfigured { config });
                    }
                    UserControlRequest::ConfigureWebOrigins {
                        origins,
                        trust_roots_pem,
                    } => {
                        let (enabled, origins) = client
                            .configure_web_origins(origins, trust_roots_pem)
                            .await?;
                        return Ok(UserControlResponse::WebOriginsConfigured { enabled, origins });
                    }
                    UserControlRequest::OpenWebProxy { peer, url } => {
                        let node_id: miocube_types::NodeId = peer
                            .parse()
                            .map_err(|_| ClientError::from("目标设备标识格式无效。"))?;
                        let target = miocube_native::protocol_types::endpoint_id(node_id)
                            .map_err(|_| ClientError::from("目标设备标识格式无效。"))?;
                        let session = client.open_web_proxy(target.into(), &url).await?;
                        return Ok(UserControlResponse::WebProxyOpened { session });
                    }
                    request => {
                        let editing_acl =
                            matches!(request, UserControlRequest::SetRemoteProviderPolicy { .. });
                        return match Box::pin(host_features::call(client, &path, request)).await {
                            Err(error) if error.code() == Code::SavedApplyPending => {
                                Err(pending_activation())
                            }
                            Err(error) if editing_acl && error.code() == Code::Conflict => {
                                Err(acl_conflict())
                            }
                            result => Ok(result?),
                        };
                    }
                }
            }
        }
        Ok(UserControlResponse::Ok)
    }

    async fn list_terminal_workspaces(&self, peer: &str) -> Result<Vec<String>, String> {
        match self {
            Self::Service(control) => {
                match rpc(
                    control.as_ref(),
                    UserControlRequest::ListTerminalWorkspaces {
                        peer: peer.to_owned(),
                    },
                )
                .await
                {
                    Ok(UserControlResponse::TerminalWorkspaces { workspaces }) => Ok(workspaces),
                    Ok(_) => Err("后台服务返回了意外的终端会话响应。".into()),
                    Err(error) => Err(error.to_string()),
                }
            }
            Self::Standalone(client, _) => {
                let node_id: miocube_types::NodeId = peer
                    .parse()
                    .map_err(|_| "目标设备标识格式无效。".to_owned())?;
                let target = miocube_native::protocol_types::endpoint_id(node_id)
                    .map_err(|_| "目标设备标识格式无效。".to_owned())?;
                match client
                    .request_terminal(
                        target.into(),
                        miocube_native::terminal::TerminalRequest::List,
                    )
                    .await
                {
                    Ok(response) => {
                        let workspaces = response
                            .get("workspaces")
                            .and_then(serde_json::Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|v| {
                                        v.as_str()
                                            .or_else(|| v.get("name").and_then(serde_json::Value::as_str))
                                            .map(ToOwned::to_owned)
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        Ok(workspaces)
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
        }
    }

    async fn end_terminal_workspace(
        &self,
        peer: &str,
        workspace: String,
    ) -> Result<Vec<String>, String> {
        match self {
            Self::Service(control) => {
                rpc_ok(
                    control.as_ref(),
                    UserControlRequest::EndTerminalWorkspace {
                        peer: peer.to_owned(),
                        workspace,
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            }
            Self::Standalone(client, _) => {
                let node_id: miocube_types::NodeId = peer
                    .parse()
                    .map_err(|_| "目标设备标识格式无效。".to_owned())?;
                let target = miocube_native::protocol_types::endpoint_id(node_id)
                    .map_err(|_| "目标设备标识格式无效。".to_owned())?;
                client
                    .request_terminal(
                        target.into(),
                        miocube_native::terminal::TerminalRequest::End { workspace },
                    )
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        self.list_terminal_workspaces(peer).await
    }

    async fn create_terminal_workspace(
        &self,
        peer: &str,
        workspace: Option<String>,
    ) -> Result<(String, Vec<String>), String> {
        let created = match self {
            Self::Service(control) => {
                match rpc(
                    control.as_ref(),
                    UserControlRequest::CreateTerminalWorkspace {
                        peer: peer.to_owned(),
                        workspace,
                    },
                )
                .await
                {
                    Ok(UserControlResponse::TerminalWorkspaceCreated { workspace }) => workspace,
                    Ok(_) => return Err("后台服务返回了意外的终端会话响应。".into()),
                    Err(error) => return Err(error.to_string()),
                }
            }
            Self::Standalone(client, _) => {
                let node_id: miocube_types::NodeId = peer
                    .parse()
                    .map_err(|_| "目标设备标识格式无效。".to_owned())?;
                let target = miocube_native::protocol_types::endpoint_id(node_id)
                    .map_err(|_| "目标设备标识格式无效。".to_owned())?;
                client
                    .create_terminal_workspace(target.into(), workspace)
                    .await
                    .map_err(|error| error.to_string())?
            }
        };
        match self.list_terminal_workspaces(peer).await {
            Ok(mut workspaces) => {
                if !created.is_empty() && !workspaces.contains(&created) {
                    workspaces.push(created.clone());
                }
                Ok((created, workspaces))
            }
            Err(_) if !created.is_empty() => Ok((created.clone(), vec![created])),
            Err(error) => Err(error),
        }
    }

    async fn close_web_proxy(&self, id: &str) -> Result<bool, ClientError> {
        match self {
            Self::Service(control) => {
                match rpc(
                    control.as_ref(),
                    UserControlRequest::CloseWebProxy { id: id.to_owned() },
                )
                .await?
                {
                    UserControlResponse::WebProxyClosed { closed } => Ok(closed),
                    _ => Err("后台服务返回了意外的控制响应。".into()),
                }
            }
            Self::Standalone(client, _) => Ok(client.close_web_proxy(id).await),
        }
    }
}

pub(super) enum JobOutcome {
    Live(UserControlResponse),
    Virtual(VirtualOutcome),
    Conflicts(super::ConflictDetail),
    TerminalWorkspaces {
        peer: String,
        result: Result<Vec<String>, String>,
    },
    TerminalWorkspaceCreated {
        peer: String,
        result: Result<(String, Vec<String>), String>,
    },
    WebProxyClosed {
        id: String,
        closed: bool,
    },
    #[cfg(any(windows, test))]
    Stream(Result<(), ClientError>),
}

pub(super) type JobResult = Result<JobOutcome, ClientError>;

const LEFT_NETWORK_FLAG_FILE: &str = "ui-left-network.flag";

fn left_network_flag_path(node_path: &std::path::Path) -> PathBuf {
    node_path
        .parent()
        .unwrap_or(node_path)
        .join(LEFT_NETWORK_FLAG_FILE)
}

/// Archive a retired standalone node directory (`<base>/node`) to a sibling
/// `<base>/node-removed-<ms>` directory so `NativeClient::create_named` /
/// `join_named` / `NativePairing::start_named` see an absent node path while
/// preserving sibling `received/` / non-node directories and keeping the old
/// node's identity files (and any inner `received/` files) intact on disk.
async fn archive_removed_node_dir(path: &std::path::Path) -> Result<(), ClientError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or("无法确定已退出节点目录的父目录")?
        .to_path_buf();
    let source = path.to_path_buf();
    let move_once = |source: PathBuf, parent: PathBuf| async move {
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if !source.exists() {
                return Ok(());
            }
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let mut archive_dir = parent.join(format!("node-removed-{stamp}"));
            let mut suffix = 1u32;
            while archive_dir.exists() {
                archive_dir = parent.join(format!("node-removed-{stamp}-{suffix}"));
                suffix += 1;
            }
            match std::fs::rename(&source, &archive_dir) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        })
        .await
        .map_err(|err| ClientError::from(err.to_string()))?
        .map_err(ClientError::from)
    };
    if let Err(first_err) = move_once(source.clone(), parent.clone()).await {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Err(second_err) = move_once(source, parent).await {
            return Err(format!(
                "已关闭旧节点，但归档已退出节点目录失败：{second_err}（首次：{first_err}）"
            )
            .into());
        }
    }
    Ok(())
}

pub(super) struct Controller {
    pub(super) commands: super::CommandLoop<Action>,
    service_identity: Option<ServiceIdentity>,
    run_id: Option<NodeRunId>,
    #[cfg(any(windows, test))]
    base: PathBuf,
    path: PathBuf,
    options: WorkerOptions,
    backend: ClientBackend,
    pub(super) poll: SnapshotPoll,
    #[cfg(windows)]
    pub(super) reconnect: Option<Pin<Box<dyn Future<Output = UserControlClient> + Send>>>,
    #[cfg(windows)]
    input_install: Option<tokio::task::JoinHandle<bool>>,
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
    /// 记录本机是否由用户主动触发退出当前网络，并持久化至 data_dir/ui-left-network.flag。
    self_left: bool,
    /// 服务模式下用户在 Contacting/AwaitingApproval 点击「取消申请」后的本地抑制标记。
    /// Windows 后台服务当前 IPC 协议未提供撤回已提交入网请求的 RPC，本地停止等待并退回 Stage::New。
    service_join_cancelled: bool,
    /// 独立模式新建/入网保存成功后，待节点正式成为成员后最佳努力开启默认 Files 服务。
    pending_default_files_init: bool,
    created_terminal_seq: u64,
    #[cfg(any(windows, test))]
    pub(super) shares: FileController,
    #[cfg(target_os = "android")]
    android_files: shares::RateTracker,
    #[cfg(windows)]
    desktop_input_error: bool,
    #[cfg(windows)]
    desktop_stream: Option<crate::desktop_stream::Controller>,
    #[cfg(any(windows, target_os = "android", test))]
    links: crate::links::Controller,
    // Desktop standalone owns the lease for the worker lifetime. On Android
    // this slot is only used during interactive pairing, never for attachment.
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
        let path = base.join("node");
        let self_left = left_network_flag_path(&path).is_file();
        Self {
            commands: super::CommandLoop::new(),
            service_identity: None,
            run_id: None,
            path,
            #[cfg(any(windows, test))]
            base,
            options,
            backend: ClientBackend::Standalone,
            poll: SnapshotPoll::default(),
            #[cfg(windows)]
            reconnect: None,
            #[cfg(windows)]
            input_install: None,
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
            self_left,
            service_join_cancelled: false,
            pending_default_files_init: false,
            created_terminal_seq: 0,
            #[cfg(any(windows, test))]
            shares: FileController::new(selection_tx),
            #[cfg(target_os = "android")]
            android_files: Default::default(),
            #[cfg(windows)]
            desktop_input_error: false,
            #[cfg(windows)]
            desktop_stream: None,
            #[cfg(any(windows, target_os = "android", test))]
            links: links::Controller::default(),
            lease: None,
        }
    }

    fn mark_self_left(&mut self) {
        self.self_left = true;
        let flag = left_network_flag_path(&self.path);
        if let Some(parent) = flag.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&flag, b"self_left\n");
        self.change(|state| state.removed_reason = RemovedReason::SelfLeft);
    }

    fn clear_self_left(&mut self) {
        self.self_left = false;
        let flag = left_network_flag_path(&self.path);
        let _ = std::fs::remove_file(flag);
    }

    fn resolved_removed_reason(&mut self) -> RemovedReason {
        if self.self_left || left_network_flag_path(&self.path).is_file() {
            self.self_left = true;
            RemovedReason::SelfLeft
        } else {
            RemovedReason::Kicked
        }
    }

    #[cfg(windows)]
    async fn run_elevated_service_control(
        service_name: String,
        start: bool,
    ) -> Result<(), ClientError> {
        let result = tokio::task::spawn_blocking(move || {
            miocube_native::windows_service::scm::trigger_elevated_service_control(
                &service_name,
                start,
            )
        })
        .await
        .map_err(|error| ClientError::from(error.to_string()))?;
        result.map_err(ClientError::from)
    }

    async fn cancel_join(&mut self) -> Result<(), ClientError> {
        const SERVICE_CANCEL_NOTE: &str = "已取消加入申请（服务模式下如请求已送达后台或管理员，无法从服务端撤回，当前已停止本地等待并返回首页）。";
        match &self.backend {
            ClientBackend::Standalone => {
                if self.pairing.is_some() {
                    self.cancel_standalone_pair().await?;
                    self.clear_self_left();
                    self.change(|state| {
                        state.removed_reason = RemovedReason::Unknown;
                        state.message = "已取消加入申请。".into();
                    });
                    return Ok(());
                }
                let current_stage = self
                    .state
                    .lock()
                    .expect("onboarding view state")
                    .stage
                    .clone();
                if let Some(client) = self.client.clone() {
                    let status = client.status().await;
                    drop(client);
                    if status.admission == AdmissionStage::Complete && !status.membership_ended {
                        return Err("本机已完成入网，无法取消申请。".into());
                    }
                    let was_removed = status.membership_ended || current_stage == Stage::Removed;
                    let feedback = if was_removed {
                        "已清理原网络凭据，可加入其他网络或创建新网络。".to_owned()
                    } else {
                        "已取消加入申请。".to_owned()
                    };
                    self.invitation = None;
                    self.clear_self_left();
                    #[cfg(not(target_os = "android"))]
                    {
                        let client = self.take_standalone_client();
                        self.stop_session_work().await;
                        if let Some(client) = client {
                            let _ = Box::pin(client.retire_runtime()).await;
                            drop(client);
                        }
                        let remove_node_dir = |path: PathBuf| async move {
                            tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&path)
                            {
                                Ok(()) => Ok(()),
                                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                                Err(err) => Err(err),
                            })
                            .await
                            .map_err(|err| ClientError::from(err.to_string()))?
                            .map_err(ClientError::from)
                        };
                        if let Err(first_err) = remove_node_dir(self.path.clone()).await {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            if let Err(second_err) = remove_node_dir(self.path.clone()).await {
                                return Err(format!(
                                    "已停止本地等待，但清理未完成入网目录失败：{second_err}（首次：{first_err}）"
                                )
                                .into());
                            }
                        }
                        #[cfg(any(windows, test))]
                        let seq = self.links.next_seq().await;
                        let scope = self.commands.epoch();
                        let mut state = self.state.lock().expect("onboarding view state");
                        #[cfg(any(windows, test))]
                        self.links.refresh(&mut state.links, seq, None);
                        let runtime_mode = state.runtime_mode.clone();
                        #[cfg(any(windows, test))]
                        let links = std::mem::take(&mut state.links);
                        *state = Snapshot {
                            scope,
                            stage: Stage::New,
                            removed_reason: RemovedReason::Unknown,
                            runtime_mode,
                            #[cfg(windows)]
                            host_selected: true,
                            message: feedback,
                            #[cfg(any(windows, test))]
                            links,
                            ..Snapshot::default()
                        };
                        #[cfg(windows)]
                        if let Some(stream) = &self.desktop_stream {
                            stream.seed_view(&mut state.desktop_stream);
                        }
                    }
                    #[cfg(target_os = "android")]
                    {
                        let _ = self.request_android_host(false).await;
                        drop(self.take_standalone_client());
                        self.stop_session_work().await;
                        if self.client.is_none() {
                            let path = self.path.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = std::fs::remove_dir_all(&path);
                            })
                            .await;
                        }
                        let scope = self.commands.epoch();
                        self.change(|state| {
                            state.scope = scope;
                            state.stage = Stage::New;
                            state.removed_reason = RemovedReason::Unknown;
                            state.network_paused = false;
                            state.android_has_identity = false;
                            state.devices.clear();
                            state.requests.clear();
                            state.code.clear();
                            state.last_error = None;
                            state.message = feedback;
                        });
                    }
                    return Ok(());
                }
                self.invitation = None;
                self.clear_self_left();
                self.advance_epoch();
                let scope = self.commands.epoch();
                self.change(|state| {
                    state.scope = scope;
                    state.stage = Stage::New;
                    state.removed_reason = RemovedReason::Unknown;
                    state.code.clear();
                    state.devices.clear();
                    state.requests.clear();
                    state.message = "已取消加入申请。".into();
                });
                Ok(())
            }
            ClientBackend::ServiceAttached { .. } => {
                let current_stage = self
                    .state
                    .lock()
                    .expect("onboarding view state")
                    .stage
                    .clone();
                if current_stage == Stage::Pairing {
                    rpc_ok(
                        self.backend.require_control()?.as_ref(),
                        UserControlRequest::CancelPairing,
                    )
                    .await?;
                    self.service_join_cancelled = false;
                    self.clear_self_left();
                    self.advance_epoch();
                    let scope = self.commands.epoch();
                    self.change(|state| {
                        state.scope = scope;
                        state.code.clear();
                        state.stage = Stage::New;
                        state.removed_reason = RemovedReason::Unknown;
                        state.message = "已取消加入申请。".into();
                    });
                    self.start_poll().await;
                    return Ok(());
                }
                if matches!(current_stage, Stage::Ready | Stage::Recovery) {
                    return Err("本机已完成入网，无法取消申请。".into());
                }
                if current_stage == Stage::Removed {
                    return Err(
                        "服务模式下节点配置由后台服务托管。如需加入或创建全新网络，请先停止后台服务并清理节点配置目录后重试。"
                            .into(),
                    );
                }
                // 服务模式下当前 UserControlRequest 未暴露撤回服务端入网请求的 RPC：
                // 诚实取消本地等待轮询并清除待加入临时态，退回 Stage::New。
                self.service_join_cancelled = true;
                self.advance_epoch();
                let scope = self.commands.epoch();
                self.change(|state| {
                    state.scope = scope;
                    state.code.clear();
                    state.devices.clear();
                    state.requests.clear();
                    state.stage = Stage::New;
                    state.removed_reason = RemovedReason::Unknown;
                    state.message = SERVICE_CANCEL_NOTE.into();
                });
                Ok(())
            }
        }
    }

    pub(super) fn change(&self, update: impl FnOnce(&mut Snapshot)) {
        update(&mut self.state.lock().expect("onboarding view state"));
    }

    fn advance_epoch(&mut self) -> FeatureJobs {
        self.commands.advance_epoch();
        self.service_identity = None;
        self.run_id = None;
        self.change(|state| {
            state.code.clear();
            let _ = apply_virtual_network_read(state, None);
            clear_one_shot(state);
        });
        self.retire_waiters()
    }

    // Shutdown advances the command epoch at admission, before the host
    // decides whether to allow exit. Retire its other waiters there too.
    pub(super) fn retire_waiters(&mut self) -> FeatureJobs {
        self.poll.request = None;
        #[cfg(any(windows, test))]
        self.shares.invalidate_owner();
        #[cfg(windows)]
        {
            self.reconnect = None;
            self.active_client.lock().unwrap().input_revision += 1;
        }
        let retired = std::mem::take(&mut self.features);
        self.change(|state| {
            state.precodes = None;
            state.device_operations = None;
            state.netcheck = NetcheckState::Idle;
            state.recovery_verification_running = false;
            state.recovery_verification = None;
            state.backup_export = BackupExportState::Idle;
        });
        retired
    }

    #[cfg(not(target_os = "android"))]
    async fn set_client(&mut self, client: NativeClient) {
        #[cfg(target_os = "linux")]
        if let Err(error) = restore_linux_stream(&client).await {
            eprintln!("恢复 Linux 屏幕共享失败：{error}");
        }
        self.attach_client(Arc::new(client));
    }

    fn attach_client(&mut self, client: Arc<NativeClient>) {
        self.advance_epoch();
        let run_id = standalone_run_id();
        self.run_id = Some(run_id);
        #[cfg(windows)]
        {
            self.desktop_input_error = false;
            let mut active = self.active_client.lock().unwrap();
            active.notifications = None;
            active.client = Arc::downgrade(&client);
        }
        #[cfg(any(windows, test))]
        if let Some(host) = &self.standalone_host {
            host.publish(&client, run_id);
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
        self.advance_epoch();
        self.pending_default_files_init = false;
        let service_name = self.options.service_name.clone();
        #[cfg(windows)]
        let pipe_name = self.options.service_pipe_name.clone();
        #[cfg(windows)]
        {
            let mut active = self.active_client.lock().unwrap();
            active.client = std::sync::Weak::new();
            active.notifications = None;
            active.control = Some(Arc::clone(&control));
        }
        #[cfg(windows)]
        if self.desktop_stream.is_none() {
            let prefs_dir = crate::ui_preferences::user_writable_prefs_dir(Some(&self.base))
                .unwrap_or_else(|| self.base.clone());
            let stream = crate::desktop_stream::Controller::new(&prefs_dir, false);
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
            state.scope = self.commands.epoch();
            state.service_access_tier = None;
            #[cfg(windows)]
            {
                state.host_selected = true;
            }
            state.runtime_mode = RuntimeMode::ServiceAttached {
                service_name,
                pipe_connected: true,
                agent_active: false,
                agent_session_id: None,
            };
        });
    }

    async fn prepare_recovery_file(
        &self,
        passphrase: LocalApiSecret,
    ) -> Result<super::PreparedRecoveryFile, ClientError> {
        use super::{PreparedRecoveryFile, RecoveryFileOrigin};

        if passphrase.is_empty() {
            return Err(super::RECOVERY_PASSPHRASE_REQUIRED.into());
        }
        let (ciphertext, origin) = match &self.backend {
            ClientBackend::Standalone => {
                let (text, origin) = self.client()?.prepare_recovery_file(&passphrase).await?;
                (text, RecoveryFileOrigin::Standalone(origin))
            }
            #[cfg(all(target_os = "android", not(test)))]
            ClientBackend::ServiceAttached { .. } => {
                return Err("系统文档保存需要本机节点。".into());
            }
            #[cfg(any(not(target_os = "android"), test))]
            ClientBackend::ServiceAttached { .. } => {
                let control = self.backend.require_control()?;
                if !control.supports_encrypted_recovery_export() {
                    return Err("请先更新 MioCube 后台服务，再导出加密恢复卡。".into());
                }
                let (node, network, run_id) = service_recovery_identity(control.as_ref()).await?;
                let UserControlResponse::RecoveryCard { card_text, origin } = rpc(
                    control.as_ref(),
                    UserControlRequest::ExportRecoveryCard {
                        passphrase: passphrase.clone(),
                    },
                )
                .await?
                else {
                    return Err("后台服务返回了意外的恢复卡导出响应".into());
                };
                let text = tokio::task::spawn_blocking(move || -> Result<_, ClientError> {
                    use miocube_native::recovery_card::RecoveryCard;
                    let card = RecoveryCard::import_encrypted(&card_text, &passphrase)
                        .map_err(|_| "后台服务返回的恢复卡无法用此口令解密。")?;
                    if miocube_types::NetworkId::from(card.anchor()) != network {
                        return Err("后台服务返回的恢复卡不属于原私有网。".into());
                    }
                    Ok(card_text)
                })
                .await??;
                (
                    text,
                    RecoveryFileOrigin::Service {
                        connection: Arc::downgrade(control),
                        run_id,
                        origin,
                        node,
                        network,
                    },
                )
            }
        };
        Ok(PreparedRecoveryFile {
            ciphertext,
            origin,
            #[cfg(target_os = "android")]
            android_client: Arc::downgrade(self.client.as_ref().ok_or("节点尚未打开")?),
        })
    }

    #[cfg(any(not(target_os = "android"), test))]
    async fn save_recovery_file(
        &self,
        file: super::PreparedRecoveryFile,
        destination: PathBuf,
    ) -> Result<(), ClientError> {
        use super::RecoveryFileOrigin;

        // Only the interactive process receives the destination. A saved
        // desktop file and the origin's delivery receipt are separate steps.
        let write = async move {
            tokio::task::spawn_blocking(move || {
                miocube_native::windows_service::user_bridge::write_recovery_card_file(
                    &destination,
                    &file.ciphertext,
                )
            })
            .await
        };
        match file.origin {
            #[cfg(all(target_os = "linux", feature = "linux-gui"))]
            RecoveryFileOrigin::Uds(_) => return Err("恢复卡来自另一条连接。".into()),
            RecoveryFileOrigin::Standalone(origin) => {
                let NodeBackend::Standalone(client) = self.node_backend()? else {
                    return Err("节点已切换，未登记此次恢复卡导出。".into());
                };
                write.await??;
                client.record_recovery_file_delivery(origin).await
            }
            RecoveryFileOrigin::Service {
                connection,
                run_id,
                origin,
                node,
                network,
            } => {
                write.await??;
                let control = self.backend.require_control()?;
                if !connection.ptr_eq(&Arc::downgrade(control))
                    || service_recovery_identity(control.as_ref()).await? != (node, network, run_id)
                {
                    return Err("节点已切换，未登记此次恢复卡导出。".into());
                }
                rpc_ok(
                    control.as_ref(),
                    UserControlRequest::MarkRecoveryExported { origin },
                )
                .await
            }
        }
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
        self.advance_epoch();
        let message = message.into();
        if let ClientBackend::ServiceAttached {
            service_name,
            control,
            ..
        } = &mut self.backend
        {
            let existing = control.take();
            let service_name = service_name.clone();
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
            state.scope = self.commands.epoch();
            state.service_access_tier = None;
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
            state.web_origins.clear();
            state.web_trust_roots_pem.clear();
            state.terminal_provider = None;
            state.terminal_environments = None;
            state.last_web_proxy = None;
            state.last_created_terminal = None;
            let _ = apply_virtual_network_read(state, None);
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

    #[cfg(not(any(windows, target_os = "android")))]
    fn init_standalone_subsystems(&mut self) {
        #[cfg(test)]
        {
            self.links = crate::links::Controller::start(&self.base, &self.state);
        }
    }

    pub(super) async fn open(&mut self) -> Result<(), ClientError> {
        #[cfg(target_os = "android")]
        if let Some(store) = crate::android_stream_viewer::shared_android_prefs_store() {
            let prefs = store.current();
            let peer_caps = store.all_peer_caps();
            self.change(|state| {
                state.desktop_stream.set_prefs(prefs);
                state.desktop_stream.replace_all_peer_caps(peer_caps);
            });
        }
        #[cfg(all(test, not(any(windows, target_os = "android"))))]
        if miocube_types::desktop_stream::ViewerPrefs::path_in(&self.base).is_file() {
            let store = miocube_native::desktop_stream::ViewerPrefsStore::open(self.base.clone());
            let prefs = store.current();
            let peer_caps = store.all_peer_caps();
            self.change(|state| {
                state.desktop_stream.set_prefs(prefs);
                state.desktop_stream.replace_all_peer_caps(peer_caps);
            });
        }
        #[cfg(target_os = "android")]
        tokio::spawn(super::read_android_boot(self.state.clone(), async {
            tokio::task::spawn_blocking(crate::android_bridge::auto_start_on_boot)
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
        }));
        #[cfg(windows)]
        if !self.options.standalone_only {
            use miocube_native::windows_service::scm::{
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
                let prefs_dir = crate::ui_preferences::user_writable_prefs_dir(Some(&self.base))
                    .unwrap_or_else(|| self.base.clone());
                let stream = crate::desktop_stream::Controller::new(&prefs_dir, false);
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
                self.change(|state| {
                    state.message = "正在连接后台服务…".into();
                });
                self.start_reconnect();
                return Ok(());
            }
        }

        self.backend = ClientBackend::Standalone;
        self.change(|state| state.runtime_mode = RuntimeMode::Standalone);
        #[cfg(not(target_os = "android"))]
        {
            self.init_standalone_subsystems();
            let lease = HostLease::acquire(&self.path)?;
            self.path = lease.directory().to_path_buf();
            self.lease = Some(lease);
            #[cfg(windows)]
            self.change(|state| state.host_selected = true);
            if !self.path.exists() {
                self.change(|state| state.stage = Stage::New);
                return Ok(());
            }
            self.open_saved_standalone().await?;
        }
        self.refresh().await;
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    async fn open_saved_standalone(&mut self) -> Result<(), ClientError> {
        let client = NativeClient::open(&self.path, Ipv4Addr::UNSPECIFIED).await?;
        self.invitation = client.saved_invitation().await.ok().flatten();
        self.set_client(client).await;
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub(super) async fn refresh_android_attachment(&mut self) {
        use crate::android_bridge::android_host_snapshot;

        if self.is_service_attached() {
            return;
        }
        let mut host = android_host_snapshot();
        if let Some(current) = &self.client
            && !host
                .client
                .as_ref()
                .is_some_and(|next| Arc::ptr_eq(current, next))
        {
            drop(self.take_standalone_client());
            self.invitation = None;
            self.android_files = Default::default();
            if host.client.is_none() {
                // Publish detachment before waiting for old session jobs.
                self.publish_android_host(&host);
                self.stop_session_work().await;
                return;
            }
            // A restart overtook the last poll. Don't keep its client across cleanup.
            drop(host);
            self.stop_session_work().await;
            host = android_host_snapshot();
        }
        if self.client.is_none()
            && let Some(client) = &host.client
        {
            self.invitation = client.saved_invitation().await.ok().flatten();
            self.attach_client(client.clone());
        }
        self.publish_android_host(&host);
    }

    #[cfg(target_os = "android")]
    fn publish_android_host(
        &self,
        host: &crate::android_bridge::AndroidHostSnapshot<Arc<NativeClient>>,
    ) {
        // A live lease already owns an opened identity. Only an unattached
        // profile needs a disk check to distinguish New from Stopped.
        let has_identity = host.client.is_some() || self.path.join("node.key").is_file();
        let pairing = self.pairing.is_some();
        self.change(|state| {
            state.apply_android_host(host, has_identity, pairing);
            if !state.android_host_attached {
                state.scope = self.commands.epoch();
            }
        });
    }

    #[cfg(target_os = "android")]
    async fn request_android_host(&mut self, start: bool) -> Result<ApiResponse, ApiResponse> {
        use crate::android_bridge::{AndroidHostState, request_host_start, request_host_stop};

        let result = tokio::task::spawn_blocking(move || {
            if start {
                request_host_start()
            } else {
                request_host_stop()
            }
        })
        .await
        .unwrap_or_else(|error| AndroidHostState::Failed(error.to_string()));
        self.refresh_android_attachment().await;
        match result {
            AndroidHostState::Failed(message) => Err(ApiResponse::Error {
                code: Code::NotRunning,
                message,
            }),
            _ => Ok(ApiResponse::Ok),
        }
    }

    #[cfg(target_os = "android")]
    async fn standalone_up(&mut self) -> Result<ApiResponse, ApiResponse> {
        self.request_android_host(true).await
    }

    #[cfg(target_os = "android")]
    async fn standalone_down(&mut self) -> Result<ApiResponse, ApiResponse> {
        self.request_android_host(false).await
    }

    #[cfg(not(target_os = "android"))]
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
        if let Err(error) = Box::pin(self.open_saved_standalone()).await {
            self.change(|state| {
                state.stage = previous;
                state.last_error = diagnostics::record_error(error.to_string());
            });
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

    #[cfg(not(target_os = "android"))]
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
        self.pending_default_files_init = false;
        #[cfg(any(windows, test))]
        let seq = self.links.next_seq().await;
        let mut state = self.state.lock().unwrap();
        #[cfg(any(windows, test))]
        self.links.refresh(&mut state.links, seq, None);
        *state = Snapshot {
            scope: self.commands.epoch(),
            stage: Stage::Down,
            #[cfg(windows)]
            host_selected: true,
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

    #[cfg(windows)]
    pub(super) async fn finish_preparation(
        &mut self,
        prepared: Result<(u64, String, ShareApproval), ClientError>,
    ) -> Result<(), ClientError> {
        let (id, peer, _approval) = prepared?;
        let host = self.backend.command_target(self.client.as_deref())?;
        self.poll.invalidate();
        self.shares.submit_prepared(&host, id, peer).await
    }

    pub(super) async fn perform(&mut self, action: Action) -> Result<(), ClientError> {
        self.poll.invalidate();
        #[cfg(windows)]
        let stream_open = matches!(
            action,
            Action::DesktopStream(
                crate::desktop_stream::Action::Open(_)
                    | crate::desktop_stream::Action::OpenDisplay { .. }
            )
        );
        let service_transition = self.is_service_attached()
            && matches!(
                action,
                Action::Create(_)
                    | Action::CreateTeamWithPolicy { .. }
                    | Action::Join { .. }
                    | Action::PauseNetwork
                    | Action::ResumeNetwork
            );
        let result = self.perform_action(action).await;
        if service_transition && result.is_ok() {
            self.advance_epoch();
        }
        #[cfg(windows)]
        if stream_open {
            self.change(|state| state.desktop_stream.complete_open_request());
        }
        result
    }

    pub(super) fn finish_feature(&mut self, completion: FeatureCompletion) {
        if !self.commands.can_publish(completion.ticket) {
            return;
        }
        if let FeatureResult::Precodes(result) = &completion.result {
            let conflict = result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<LocalApiError>())
                .is_some_and(|error| error.code() == Code::Conflict);
            self.features.next_inventory = Some(
                tokio::time::Instant::now() + Duration::from_secs(if conflict { 1 } else { 30 }),
            );
        }
        self.change(|state| match completion.result {
            FeatureResult::Precodes(result) => {
                state.precodes = result.ok().map(Arc::new);
            }
            FeatureResult::Netcheck(result) => {
                state.netcheck = match result {
                    Ok(report) => NetcheckState::Ready(report),
                    Err(error) => NetcheckState::Failed(error.to_string()),
                };
            }
            FeatureResult::Verification(outcome) => {
                state.recovery_verification = Some(outcome);
                state.recovery_verification_running = false;
            }
            FeatureResult::Backup(result) => {
                state.backup_export = match result {
                    Ok(()) => BackupExportState::Saved,
                    Err(error) => BackupExportState::Failed(error.to_string()),
                };
            }
        });
    }

    fn invalidate_precodes(&mut self) {
        if let Some(task) = self.features.precodes.take() {
            task.task.abort();
        }
        self.features.next_inventory = None;
        self.change(|state| state.precodes = None);
    }

    fn refresh_precodes(&mut self, eligible: bool) {
        let Some(run_id) = self.run_id.filter(|_| eligible) else {
            self.invalidate_precodes();
            return;
        };
        if self.features.precodes.is_some()
            || self
                .features
                .next_inventory
                .is_some_and(|due| tokio::time::Instant::now() < due)
        {
            return;
        }
        let Ok(host) = self.job_host() else { return };
        self.features.precodes = Some(FeatureTask::spawn(
            self.commands.issue_ticket(),
            || FeatureResult::Precodes(Err("预授权码读取中断。".into())),
            async move { FeatureResult::Precodes(read_precodes(host, run_id).await) },
        ));
    }

    async fn refresh_operations(&self, message: String) -> Result<(), ClientError> {
        let run_id = self.run_id.ok_or("请先刷新当前节点。")?;
        let result = self
            .job_host()?
            .device(run_id, DeviceConfirmation::List)
            .await;
        self.change(|state| {
            state.device_operations = result.as_ref().ok().cloned().map(Arc::new);
            state.message = message.clone();
        });
        result
            .map(drop)
            .map_err(|error| format!("{message}读取待确认操作失败：{error}").into())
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
        self.features.netcheck = Some(FeatureTask::spawn(
            self.commands.issue_ticket(),
            || FeatureResult::Netcheck(Err("网络体检任务已停止。".into())),
            async move {
                let result = if let Some(control) = control {
                    match rpc(control.as_ref(), UserControlRequest::RunNetcheck).await {
                        Ok(UserControlResponse::Netcheck(report)) => Ok(report),
                        Ok(_) => Err("后台服务未返回网络体检结果。".into()),
                        Err(error) => Err(error),
                    }
                } else {
                    Ok(host_features::run_host_netcheck(client.as_deref()).await)
                };
                FeatureResult::Netcheck(result)
            },
        ));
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
        self.change(|state| {
            state.recovery_verification_running = true;
            state.recovery_verification = None;
        });
        self.features.secret = Some(FeatureTask::spawn(
            self.commands.issue_ticket(),
            || {
                FeatureResult::Verification(VerifyRecoveryOutcome {
                    ok: false,
                    network_id: None,
                    message: "恢复卡验证任务已停止。".into(),
                })
            },
            async move {
                let result = async {
                    let payload = match source {
                        RecoveryCardSource::File(path) => read_recovery_card_file(path).await?,
                        RecoveryCardSource::Pasted(payload) => payload,
                    };
                    verify_recovery_card(payload, passphrase).await
                }
                .await;
                FeatureResult::Verification(match result {
                    Ok(network_id) => VerifyRecoveryOutcome {
                        ok: true,
                        network_id: Some(network_id),
                        message: "恢复卡验证通过。".into(),
                    },
                    Err(error) => VerifyRecoveryOutcome {
                        ok: false,
                        network_id: None,
                        message: error.to_string(),
                    },
                })
            },
        ));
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
        self.features.secret = Some(FeatureTask::spawn(
            self.commands.issue_ticket(),
            || FeatureResult::Backup(Err("备份导出任务已停止。".into())),
            async move {
                let result = async move {
                    if !service_attached {
                        let client = client.ok_or("节点尚未打开")?;
                        return Ok(
                            host_features::export_host_backup(&client, path, passphrase).await?
                        );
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
                FeatureResult::Backup(result)
            },
        ));
        Ok(())
    }

    fn clear_one_shot(&self) {
        self.change(clear_one_shot);
    }

    fn job_host(&self) -> Result<JobHost, ClientError> {
        if self.is_service_attached() {
            Ok(JobHost::Service(self.backend.require_control()?.clone()))
        } else {
            Ok(JobHost::Standalone(
                self.client.clone().ok_or("节点尚未打开")?,
                self.path.clone(),
            ))
        }
    }

    async fn perform_live_feature(
        &mut self,
        request: UserControlRequest,
    ) -> Result<(), ClientError> {
        let response = self.job_host()?.live(request).await?;
        self.apply_live_feature(response)
    }

    fn apply_live_feature(&self, response: UserControlResponse) -> Result<(), ClientError> {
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
            UserControlResponse::TerminalWorkspaceCreated { .. } => {}
            UserControlResponse::TerminalEnvironments { environments } => {
                self.change(|state| {
                    state.terminal_environments = Some(environments);
                });
            }
            UserControlResponse::TerminalProviderConfigured { config } => {
                self.change(|state| {
                    state.terminal_provider = Some(config.clone());
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .terminal_provider = Some(config);
                });
            }
            UserControlResponse::WebOriginsConfigured { origins, .. } => {
                self.change(|state| {
                    state.web_origins = origins.clone();
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .web_origins = origins;
                });
            }
            UserControlResponse::WebProxyOpened { session } => {
                self.change(|state| {
                    state.last_web_proxy = Some(session);
                });
            }
            UserControlResponse::WebProxyClosed { .. } => {
                self.change(|state| {
                    state.last_web_proxy = None;
                });
            }
            _ => return Err("后台服务返回了意外的控制响应。".into()),
        }
        Ok(())
    }

    async fn perform_network_lifecycle(&mut self, resume: bool) -> Result<(), ClientError> {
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
            Ok(ApiResponse::Ok) => {
                // Android's host can acknowledge a transition before the
                // attachment changes on the next refresh.
                #[cfg(target_os = "android")]
                self.advance_epoch();
                Ok(())
            }
            Err(ApiResponse::Error { message, .. }) => Err(message.into()),
            _ => unreachable!("up and down only return Ok or a coded error"),
        }
    }

    pub(super) async fn start_job(
        &mut self,
        action: Action,
    ) -> Result<super::LocalJob<JobResult>, ClientError> {
        self.poll.invalidate();
        self.change(|state| state.message.clear());
        let host = self.job_host()?;
        // Standalone capture setup needs the window owner's media controller.
        #[cfg(any(windows, test))]
        if !self.is_service_attached() {
            let enabled = match &action {
                #[cfg(windows)]
                Action::SetLocalServiceEnabled {
                    service: AclService::DesktopStream,
                    enabled,
                } => Some(*enabled),
                Action::DesktopStream(crate::desktop_stream::Action::HostEnabled(enabled)) => {
                    Some(*enabled)
                }
                _ => None,
            };
            if let Some(enabled) = enabled {
                self.perform_stream(crate::desktop_stream::Action::HostEnabled(enabled))
                    .await?;
                return Ok(Box::pin(async {
                    Ok(JobOutcome::Live(UserControlResponse::Ok))
                }));
            }
        }
        match action {
            Action::ListTerminalWorkspaces { ref peer }
            | Action::CreateTerminalWorkspace { ref peer, .. } => {
                let key = peer.clone();
                self.change(|state| {
                    let entry = state.terminal_workspaces.entry(key).or_default();
                    entry.loading = true;
                    entry.error = None;
                });
                Ok(Box::pin(host.run(action)))
            }
            Action::SubnetConflicts(query) => {
                self.state.lock().unwrap().virtual_network_member()?;
                let JobHost::Service(control) = host else {
                    return Err("当前宿主不提供分页冲突详情。".into());
                };
                self.change(|state| state.conflict_page = None);
                Ok(Box::pin(async move {
                    service_ipc::subnet_conflicts(control.as_ref(), query)
                        .await
                        .map(JobOutcome::Conflicts)
                }))
            }
            #[cfg(target_os = "android")]
            action @ Action::ReconfirmSubnetRoute { .. } => {
                let work = VirtualWork::prepare(&self.state, action)?;
                Ok(Box::pin(async move {
                    host.target()
                        .run_virtual(work)
                        .await
                        .map(JobOutcome::Virtual)
                }))
            }
            action @ (Action::RefreshVirtualNetwork
            | Action::SetVirtualNetworkEnabled(_)
            | Action::SetVirtualNetworkPool { .. }
            | Action::ClaimVirtualIpConflict { .. }
            | Action::AdvertiseSubnetRoute { .. }
            | Action::WithdrawSubnetRoute { .. }
            | Action::ApproveSubnetRoute { .. }
            | Action::RevokeSubnetRoute { .. }
            | Action::AcceptSubnetRoute { .. }
            | Action::UnacceptSubnetRoute { .. }
            | Action::RefreshVirtualNetworkAcl { .. }
            | Action::SetVirtualIpRule { .. }
            | Action::SetSubnetRule { .. }) => {
                let work = VirtualWork::prepare(&self.state, action)?;
                Ok(Box::pin(async move {
                    host.target()
                        .run_virtual(work)
                        .await
                        .map(JobOutcome::Virtual)
                }))
            }
            action => Ok(Box::pin(host.run(action))),
        }
    }

    pub(super) fn finish_job(&mut self, outcome: JobResult) -> Result<(), ClientError> {
        self.poll.invalidate();
        match outcome? {
            JobOutcome::Virtual(result) => result.apply(&self.state),
            JobOutcome::Conflicts(detail) => {
                let mut state = self.state.lock().unwrap();
                state.virtual_network_member()?;
                state.conflict_page = Some(detail);
                Ok(())
            }
            JobOutcome::TerminalWorkspaces { peer, result } => {
                let mut state = self.state.lock().unwrap();
                let entry = state.terminal_workspaces.entry(peer).or_default();
                entry.loading = false;
                match result {
                    Ok(workspaces) => {
                        entry.workspaces = workspaces;
                        entry.error = None;
                    }
                    Err(err) => {
                        entry.error = Some(err);
                    }
                }
                Ok(())
            }
            JobOutcome::TerminalWorkspaceCreated { peer, result } => {
                let mut state = self.state.lock().unwrap();
                let entry = state.terminal_workspaces.entry(peer.clone()).or_default();
                entry.loading = false;
                match result {
                    Ok((created, workspaces)) => {
                        entry.workspaces = workspaces;
                        entry.error = None;
                        if !created.is_empty() {
                            self.created_terminal_seq = self.created_terminal_seq.saturating_add(1);
                            state.last_created_terminal =
                                Some((self.created_terminal_seq, peer, created));
                        }
                    }
                    Err(err) => {
                        entry.error = Some(err);
                    }
                }
                Ok(())
            }
            JobOutcome::WebProxyClosed { id, closed: _ } => {
                let mut state = self.state.lock().unwrap();
                if state
                    .last_web_proxy
                    .as_ref()
                    .is_some_and(|session| session.id == id)
                {
                    state.last_web_proxy = None;
                }
                Ok(())
            }
            #[cfg(any(windows, test))]
            JobOutcome::Stream(result) => {
                #[cfg(windows)]
                if let Some(stream) = self.desktop_stream.as_mut() {
                    stream.record_action_result(&result);
                }
                result
            }
            JobOutcome::Live(response) => self.apply_live_feature(response),
        }
    }

    async fn perform_action(&mut self, action: Action) -> Result<(), ClientError> {
        self.change(|state| state.message.clear());
        match action {
            Action::PauseNetwork => self.perform_network_lifecycle(false).await?,
            Action::ResumeNetwork => {
                self.service_join_cancelled = false;
                self.perform_network_lifecycle(true).await?;
            }
            #[cfg(target_os = "android")]
            Action::SetAutoStartOnBoot(enabled) => {
                let result = tokio::task::spawn_blocking(move || {
                    crate::android_bridge::set_auto_start_on_boot(enabled)
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                self.change(|state| match result {
                    Ok(()) => {
                        state.auto_start_on_boot = Some(Ok(enabled));
                        state.auto_start_write_error = None;
                    }
                    Err(error) => state.auto_start_write_error = Some(error),
                });
            }
            Action::RunNetcheck => self.start_netcheck()?,
            Action::VerifyRecoveryCard { source, passphrase } => {
                self.start_recovery_verification(source, passphrase)?;
            }
            Action::ExportEncryptedBackup { path, passphrase } => {
                self.start_backup_export(path, passphrase)?;
            }
            Action::ClearOneShotSecret => self.clear_one_shot(),
            Action::CreatePrecode {
                note,
                ttl_secs,
                max_uses,
            } => {
                self.clear_one_shot();
                self.invalidate_precodes();
                self.perform_live_feature(UserControlRequest::CreatePrecode {
                    note,
                    ttl_secs,
                    max_uses,
                })
                .await?;
            }
            Action::RevokePrecode { id } => {
                self.invalidate_precodes();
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
                self.perform_live_feature(UserControlRequest::CreateGuestInvitation {
                    alias,
                    services: vec![service.as_str().to_owned()],
                    ttl_secs,
                })
                .await
                .map_err(guest_error)?;
            }
            Action::RevokeGuest { id } => {
                self.perform_live_feature(UserControlRequest::RevokeGuest { id })
                    .await
                    .map_err(guest_error)?;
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
            #[cfg(windows)]
            Action::ControlBackgroundService(start) => {
                let service_name = self.options.service_name.clone();
                Self::run_elevated_service_control(service_name, start).await?;
                self.change(|state| {
                    state.message = if start {
                        "已请求以管理员权限启动后台服务。".into()
                    } else {
                        "已请求以管理员权限停止后台服务。".into()
                    };
                });
            }
            #[cfg(windows)]
            Action::RestartBackgroundService => {
                use miocube_native::windows_service::scm::{
                    ServiceStatusKind, query_service_process_status,
                };
                let service_name = self.options.service_name.clone();
                let query_name = service_name.clone();
                let initial_kind = tokio::task::spawn_blocking(move || {
                    query_service_process_status(&query_name).kind()
                })
                .await
                .map_err(|error| ClientError::from(error.to_string()))?;
                if matches!(initial_kind, ServiceStatusKind::NotInstalled) {
                    return Err(
                        format!("未检测到已安装的后台服务 {service_name}，无法重启。").into(),
                    );
                }
                if !matches!(initial_kind, ServiceStatusKind::Stopped) {
                    Self::run_elevated_service_control(service_name.clone(), false)
                        .await
                        .map_err(|error| {
                            ClientError::from(format!(
                                "停止后台服务失败（需要管理员权限）：{error}"
                            ))
                        })?;
                    // 先短等 400ms，再轮询 SCM 确认停止完成（上限约 4 秒），避免立即启动撞上 STOP_PENDING。
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    for _ in 0..14 {
                        let poll_name = service_name.clone();
                        let kind = tokio::task::spawn_blocking(move || {
                            query_service_process_status(&poll_name).kind()
                        })
                        .await
                        .map_err(|error| ClientError::from(error.to_string()))?;
                        if matches!(
                            kind,
                            ServiceStatusKind::Stopped | ServiceStatusKind::Unknown
                        ) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
                Self::run_elevated_service_control(service_name.clone(), true)
                    .await
                    .map_err(|error| {
                        ClientError::from(format!(
                            "后台服务已停止，但重新启动失败（需要管理员权限）：{error}"
                        ))
                    })?;
                if self.is_service_attached() {
                    self.mark_service_disconnected("已请求以管理员权限重启后台服务，正在重新连接…");
                    self.change(|state| {
                        state.last_error = None;
                        state.message = "已请求以管理员权限重启后台服务，正在重新连接…".into();
                    });
                    self.start_reconnect();
                } else {
                    self.change(|state| {
                        state.message = "已请求以管理员权限重启后台服务。".into();
                    });
                }
            }
            #[cfg(not(windows))]
            Action::RestartBackgroundService => {
                return Err("当前平台未安装 Windows 后台服务，无法执行服务重启。".into());
            }
            #[cfg(any(windows, test))]
            Action::DesktopInput(action) => self.node_backend()?.desktop_input(action).await?,
            #[cfg(target_os = "android")]
            Action::Files(action) => perform_file_command(&self.node_backend()?, action).await?,
            #[cfg(all(not(target_os = "android"), any(windows, test)))]
            Action::Files(action) => {
                let host = self.backend.command_target(self.client.as_deref())?;
                self.shares.perform(&host, action).await?;
            }
            #[cfg(windows)]
            Action::ExternalShare(selection, requested, done) => {
                let actual = self
                    .state
                    .lock()
                    .expect("onboarding view state")
                    .share_host();
                let host = if let Err(error) = actual.and_then(|actual| requested.check(&actual)) {
                    Err(error.into())
                } else if selection.temporary_owner.is_some_and(|owner| {
                    self.is_service_attached() || owner != self.commands.epoch().share_owner()
                }) {
                    Err("分享接收节点已更换，请重新分享。".into())
                } else if self.state.lock().expect("onboarding view state").stage == Stage::Ready {
                    self.backend.command_target(self.client.as_deref())
                } else {
                    Err("请先在 MioCube 完成入网，再分享文件。".into())
                };
                if let Some(commit) = self.shares.select_external(host, selection.paths, done)? {
                    self.change(|state| commit.publish(state));
                }
            }
            #[cfg(any(windows, target_os = "android", test))]
            Action::DesktopStream(action) => self.perform_stream(action).await?,
            #[cfg(any(windows, target_os = "android", test))]
            Action::StartPing(network, peer) => match &self.backend {
                ClientBackend::Standalone => {
                    let client = self.client.clone().ok_or("节点尚未打开")?;
                    start_native_ping(&mut self.links, client, self.state.clone(), network, peer);
                }
                ClientBackend::ServiceAttached { .. } => {
                    let control = self.backend.require_control()?.clone();
                    let run_id = self.run_id.ok_or("后台节点尚未就绪，请刷新后再试。")?;
                    start_ipc_ping(
                        &mut self.links,
                        control,
                        self.state.clone(),
                        network,
                        peer,
                        run_id,
                    );
                }
            },
            #[cfg(any(windows, target_os = "android", test))]
            Action::StopPing(network, peer) => self.links.stop_ping(&self.state, network, peer),
            #[cfg(any(windows, test))]
            Action::StartThroughput(network, peer, mode) => {
                let view = self.state.clone();
                match &self.backend {
                    ClientBackend::Standalone => {
                        let client = self.client.clone().ok_or("节点尚未打开")?;
                        self.links
                            .start_native_throughput(view, network, peer, mode, &client);
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?.clone();
                        start_ipc_throughput(&mut self.links, control, view, network, peer, mode);
                    }
                }
            }
            #[cfg(any(windows, test))]
            Action::StopThroughput(network, peer) => {
                self.links.stop_throughput(&self.state, network, peer);
            }
            Action::PrepareRecoveryFile {
                passphrase,
                receipt,
            } => {
                let result = self.prepare_recovery_file(passphrase).await;
                let _ = receipt.send(result.map_err(|error| error.to_string()));
            }
            #[cfg(any(not(target_os = "android"), test))]
            Action::SaveRecoveryFile {
                file,
                destination,
                receipt,
            } => {
                let result = self.save_recovery_file(file, destination).await;
                let _ = receipt.send(result.map_err(|error| error.to_string()));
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
                self.service_join_cancelled = false;
                match &self.backend {
                    ClientBackend::Standalone => {
                        self.create_standalone(alias.as_ref(), None).await?;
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
                self.clear_self_left();
                self.change(|state| state.removed_reason = RemovedReason::Unknown);
            }
            Action::CreateTeamWithPolicy {
                display_name,
                policy,
            } => {
                if let Some(policy) = &policy {
                    policy.validate().map_err(|error| error.to_string())?;
                }
                let name = display_name.unwrap_or_default();
                let alias = optional_alias(&name)?;
                self.service_join_cancelled = false;
                match &self.backend {
                    ClientBackend::Standalone => {
                        self.create_standalone(alias.as_ref(), policy.clone())
                            .await?;
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        self.change(|state| state.stage = Stage::Starting);
                        let req = match policy.clone() {
                            Some(initial_policy) => UserControlRequest::CreateTeamWithPolicy {
                                alias: alias_text(alias, name),
                                policy: initial_policy,
                            },
                            None => UserControlRequest::CreateTeam {
                                alias: alias_text(alias, name),
                            },
                        };
                        rpc_ok(control.as_ref(), req).await?;
                    }
                }
                self.clear_self_left();
                self.change(|state| {
                    state.removed_reason = RemovedReason::Unknown;
                    if let Some(policy) = policy
                        && state
                            .host_features
                            .as_ref()
                            .and_then(|f| f.network_policy.as_ref())
                            .is_none()
                    {
                        state
                            .host_features
                            .get_or_insert_with(Default::default)
                            .network_policy =
                            Some(NetworkPolicySnapshotDto::from_policy(&policy, true));
                    }
                });
            }
            Action::SaveNetworkPolicy {
                policy,
                confirmation: _,
            } => {
                policy.validate().map_err(|error| error.to_string())?;
                let snapshot = match &self.backend {
                    ClientBackend::Standalone => {
                        let client = self.client.as_ref().ok_or("节点尚未打开")?;
                        client.save_network_policy(policy).await?
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        match rpc(
                            control.as_ref(),
                            UserControlRequest::SaveNetworkPolicy { policy },
                        )
                        .await?
                        {
                            UserControlResponse::NetworkPolicySaved { snapshot } => snapshot,
                            _ => return Err("后台服务返回了意外的控制响应".into()),
                        }
                    }
                };
                self.change(|state| {
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .network_policy = Some(snapshot);
                    state.message = "已保存接入策略。".into();
                });
            }
            Action::ResetNetworkPolicyOfficial => {
                let snapshot = match &self.backend {
                    ClientBackend::Standalone => {
                        let client = self.client.as_ref().ok_or("节点尚未打开")?;
                        client.reset_network_policy_official().await?
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        match rpc(
                            control.as_ref(),
                            UserControlRequest::ResetNetworkPolicyOfficial,
                        )
                        .await?
                        {
                            UserControlResponse::NetworkPolicySaved { snapshot } => snapshot,
                            _ => return Err("后台服务返回了意外的控制响应".into()),
                        }
                    }
                };
                self.change(|state| {
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .network_policy = Some(snapshot);
                    state.message = "已恢复官方默认接入策略。".into();
                });
            }
            Action::ProbeCustomNode { url, auth_token } => {
                let (clean_url, inline_tok) = match split_url_and_token(&url) {
                    Ok(pair) => pair,
                    Err(error) => {
                        self.change(|state| {
                            state.custom_node_probe = CustomNodeProbeUiState::Failed(error);
                        });
                        return Ok(());
                    }
                };
                let effective_tok = auth_token
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| inline_tok.map(|s| s.as_str().to_owned()));
                self.change(|state| {
                    state.custom_node_probe = CustomNodeProbeUiState::Probing {
                        url: clean_url.clone(),
                    };
                });
                let probe_res: Result<
                    miocube_types::network_policy::CustomNodeProbeResult,
                    ClientError,
                > = match &self.backend {
                    ClientBackend::Standalone => {
                        if let Some(client) = self.client.as_ref() {
                            client
                                .probe_custom_node(&clean_url, effective_tok.as_deref())
                                .await
                        } else {
                            miocube_native::node_probe::probe_custom_node(
                                &clean_url,
                                effective_tok.as_deref(),
                                std::time::Duration::from_secs(5),
                            )
                            .await
                            .map_err(|e| e.to_string().into())
                        }
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        match rpc(
                            control.as_ref(),
                            UserControlRequest::ProbeCustomNode {
                                url: clean_url,
                                auth_token: effective_tok
                                    .map(miocube_types::host_ipc::LocalApiSecret::from),
                            },
                        )
                        .await
                        {
                            Ok(UserControlResponse::CustomNodeProbed { result }) => Ok(result),
                            Ok(_) => Err("后台服务返回了意外的控制响应".into()),
                            Err(err) => Err(err),
                        }
                    }
                };
                match probe_res {
                    Ok(result) => {
                        self.change(|state| {
                            state.custom_node_probe = CustomNodeProbeUiState::Ready(result);
                        });
                    }
                    Err(err) => {
                        self.change(|state| {
                            state.custom_node_probe =
                                CustomNodeProbeUiState::Failed(err.to_string());
                        });
                    }
                }
            }
            Action::ClearCustomNodeProbe => {
                self.change(|state| {
                    state.custom_node_probe = CustomNodeProbeUiState::Idle;
                });
            }
            Action::SaveLocalNetworkPrefs(mut prefs) => {
                if prefs.listen_port == Some(0) {
                    prefs.listen_port = None;
                }
                let saved = match &self.backend {
                    ClientBackend::Standalone => {
                        let client = self.client.as_ref().ok_or("节点尚未打开")?;
                        client.save_local_network_prefs(prefs).await?
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        match rpc(
                            control.as_ref(),
                            UserControlRequest::SaveLocalNetworkPrefs { prefs },
                        )
                        .await?
                        {
                            UserControlResponse::LocalNetworkPrefsSaved { prefs } => prefs,
                            _ => return Err("后台服务返回了意外的控制响应".into()),
                        }
                    }
                };
                self.change(|state| {
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .local_network_prefs = Some(saved);
                    state.message = "已保存本机网络选项。".into();
                });
            }
            Action::SetDailySubprefs(mut subprefs) => {
                if let Some(enabled) = subprefs.autostart_enabled {
                    let applied = miocube_native::windows_service::config::install_plan::set_desktop_autostart_enabled(
                        enabled,
                        None,
                    )
                    .map_err(|e| -> ClientError { e.into() })?;
                    subprefs.autostart_enabled = Some(applied);
                }
                let mut saved = match &self.backend {
                    ClientBackend::Standalone => {
                        let client = self.client.as_ref().ok_or("节点尚未打开")?;
                        client
                            .set_daily_service_subprefs(
                                miocube_types::network_policy::DailyServiceSubprefsDto {
                                    autostart_enabled: None,
                                    ..subprefs
                                },
                            )
                            .await?
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        match rpc(
                            control.as_ref(),
                            UserControlRequest::SetDailyServiceSubprefs {
                                subprefs: miocube_types::network_policy::DailyServiceSubprefsDto {
                                    autostart_enabled: None,
                                    ..subprefs
                                },
                            },
                        )
                        .await?
                        {
                            UserControlResponse::DailyServiceSubprefsSaved { subprefs: res } => res,
                            _ => return Err("后台服务返回了意外的控制响应".into()),
                        }
                    }
                };
                let user_autostart =
                    miocube_native::windows_service::config::install_plan::query_desktop_autostart_enabled()
                        .ok()
                        .or(subprefs.autostart_enabled);
                saved.autostart_enabled = user_autostart;
                self.change(|state| {
                    state.desktop_autostart_enabled = user_autostart;
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .daily_subprefs = Some(saved);
                });
            }
            Action::SetDesktopAutostart(enabled) => {
                let applied = miocube_native::windows_service::config::install_plan::set_desktop_autostart_enabled(
                    enabled,
                    None,
                )
                .map_err(|e| -> ClientError { e.into() })?;
                self.change(|state| {
                    state.desktop_autostart_enabled = Some(applied);
                    state
                        .host_features
                        .get_or_insert_with(Default::default)
                        .daily_subprefs
                        .get_or_insert_with(Default::default)
                        .autostart_enabled = Some(applied);
                });
            }
            Action::ReprobeMemberDirect { peer_id } => {
                match &self.backend {
                    ClientBackend::Standalone => {
                        let client = self.client.as_ref().ok_or("节点尚未打开")?;
                        let parsed = peer_id
                            .parse()
                            .map_err(|e| -> ClientError { format!("invalid peer id: {e}").into() })?;
                        let _ = client.reprobe_member_direct(parsed).await;
                    }
                    ClientBackend::ServiceAttached { .. } => {
                        let control = self.backend.require_control()?;
                        match rpc(
                            control.as_ref(),
                            UserControlRequest::ReprobeMemberDirect { peer: peer_id },
                        )
                        .await?
                        {
                            UserControlResponse::PingResult { .. } => {}
                            _ => return Err("后台服务返回了意外的控制响应".into()),
                        }
                    }
                }
                self.change(|state| {
                    state.message = "已发起直连重探。".into();
                });
            }
            Action::Join {
                invitation,
                alias: name,
                precode,
            } => {
                let alias = optional_alias(&name)?;
                self.service_join_cancelled = false;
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
                        self.cancel_standalone_pair().await?;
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
                self.clear_self_left();
                self.change(|state| state.removed_reason = RemovedReason::Unknown);
                #[cfg(not(target_os = "android"))]
                self.change(|state| state.stage = Stage::Contacting);
            }
            Action::Pair(name) => {
                let alias = optional_alias(&name)?;
                self.service_join_cancelled = false;
                if !self.is_service_attached() {
                    self.pair_standalone(alias).await?;
                    self.clear_self_left();
                    self.change(|state| state.removed_reason = RemovedReason::Unknown);
                    return Ok(());
                }
                let code = rpc_code(
                    self.backend.require_control()?.as_ref(),
                    UserControlRequest::StartPairing {
                        alias: alias_text(alias, name),
                    },
                )
                .await?;
                self.clear_self_left();
                self.advance_epoch();
                self.change(|state| {
                    state.scope = self.commands.epoch();
                    state.code = code;
                    state.stage = Stage::Pairing;
                    state.removed_reason = RemovedReason::Unknown;
                });
            }
            Action::CancelPair => {
                self.service_join_cancelled = false;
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
                self.advance_epoch();
                // The service may already have published the profile. Let
                // its snapshot distinguish New, Paused and a completed join.
                self.change(|state| {
                    state.code.clear();
                    state.stage = Stage::Starting;
                });
                self.start_poll().await;
            }
            Action::CancelJoin => {
                self.cancel_join().await?;
            }
            Action::Retry => {
                self.service_join_cancelled = false;
                match &self.backend {
                    ClientBackend::Standalone => {
                        let invitation = self.invitation.as_ref().ok_or("找不到原邀请")?;
                        self.client()?.new_manual_attempt(invitation).await?;
                        self.clear_self_left();
                        self.change(|state| state.removed_reason = RemovedReason::Unknown);
                    }
                    ClientBackend::ServiceAttached { control: None, .. } => {
                        #[cfg(windows)]
                        self.start_reconnect();
                    }
                    ClientBackend::ServiceAttached {
                        control: Some(control),
                        ..
                    } => {
                        rpc_ok(control.as_ref(), UserControlRequest::RetryAdmission).await?;
                        self.clear_self_left();
                        self.change(|state| state.removed_reason = RemovedReason::Unknown);
                    }
                }
            }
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
                        client.deliver_pairing(&pairing).await?;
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
                        let request = AdmissionRequest::from_ids(&applicant, &id)
                            .map_err(|_| "申请人节点 ID 或申请 ID 无效")?;
                        client.decide_admission(&request, approve).await?;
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
                let is_self_leave = action == miocube_types::device::DeviceAction::Leave
                    || (action == miocube_types::device::DeviceAction::RemoveMember
                        && self
                            .state
                            .lock()
                            .expect("onboarding view state")
                            .devices
                            .iter()
                            .any(|device| device.own && device.id == id));
                let message = match self.node_backend()? {
                    NodeBackend::Standalone(client) => {
                        manage_standalone_device(client, action, &id).await?
                    }
                    NodeBackend::Service(control) => {
                        match rpc(
                            control,
                            UserControlRequest::ManageDevice { target: id, action },
                        )
                        .await?
                        {
                            UserControlResponse::Message { message } => message,
                            UserControlResponse::Ok => "已保存这次设备权限变更。".into(),
                            _ => return Err("后台服务未确认设备变更，请刷新待确认操作。".into()),
                        }
                    }
                };
                if is_self_leave {
                    self.mark_self_left();
                }
                self.refresh_operations(message).await?;
            }
            Action::DeviceConfirmation(action) => {
                let message = if matches!(action, DeviceConfirmation::List) {
                    String::new()
                } else {
                    let run_id = self.run_id.ok_or("请先刷新当前节点。")?;
                    let view = self.job_host()?.device(run_id, action).await?;
                    if view["stage"] == "confirmed" {
                        "已确认这项操作。".into()
                    } else if matches!(action, DeviceConfirmation::Request { .. }) {
                        "已发送确认请求，请等待保管设备逐项确认。".into()
                    } else {
                        "尚未取得确认结果。".into()
                    }
                };
                self.refresh_operations(message).await?;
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
            // Direct standalone CLI calls already own the exclusive turn.
            action => {
                let outcome = self.start_job(action).await?.await;
                self.finish_job(outcome)?;
            }
        }
        Ok(())
    }
}

struct VirtualWork {
    action: Action,
    operation: &'static str,
    updating: bool,
    success: String,
    provider: Option<VerifyingKeyId>,
}

pub(super) struct VirtualOutcome {
    operation: &'static str,
    updating: bool,
    success: String,
    result: Result<(), ClientError>,
    read: VirtualNetworkRead,
}

impl VirtualWork {
    fn prepare(snapshot: &Mutex<Snapshot>, action: Action) -> Result<Self, ClientError> {
        Self::for_view(&mut snapshot.lock().expect("onboarding view state"), action)
    }

    fn for_view(state: &mut Snapshot, action: Action) -> Result<Self, ClientError> {
        let (operation, updating) = match &action {
            Action::RefreshVirtualNetwork => ("刷新虚拟组网状态", false),
            Action::SetVirtualNetworkEnabled(true) => ("启用虚拟组网", true),
            Action::SetVirtualNetworkEnabled(false) => ("关闭虚拟组网", true),
            Action::SetVirtualNetworkPool { .. } => ("应用地址池", true),
            Action::ClaimVirtualIpConflict { .. } => ("重新申领虚拟地址", true),
            Action::AdvertiseSubnetRoute { .. } => ("宣告网段", true),
            #[cfg(target_os = "android")]
            Action::ReconfirmSubnetRoute { .. } => ("重新确认 Wi-Fi 网段", true),
            Action::WithdrawSubnetRoute { .. } => ("撤回宣告", true),
            Action::ApproveSubnetRoute { .. } => ("批准提供者", true),
            Action::RevokeSubnetRoute { .. } => ("撤销批准", true),
            Action::AcceptSubnetRoute { .. } => ("接受子网路由", true),
            Action::UnacceptSubnetRoute { .. } => ("取消接受子网路由", true),
            Action::RefreshVirtualNetworkAcl { .. } => ("刷新访问规则", false),
            Action::SetVirtualIpRule { .. } => ("保存虚拟 IP 规则", true),
            Action::SetSubnetRule { .. } => ("保存子网规则", true),
            _ => unreachable!("non-virtual-network action"),
        };
        let success = match &action {
            Action::SetVirtualNetworkEnabled(true) => VIRTUAL_NETWORK_ENABLED.into(),
            Action::SetVirtualNetworkEnabled(false) => VIRTUAL_NETWORK_DISABLED.into(),
            _ => format!("已{operation}。"),
        };
        let provider = {
            state.virtual_network_member()?;
            match &action {
                Action::ClaimVirtualIpConflict { .. }
                    if state.virtual_network_stale
                        || !state
                            .virtual_network
                            .as_ref()
                            .is_some_and(VirtualNetworkStatusDto::can_claim_conflict_ip) =>
                {
                    return Err("当前没有可重新申领的地址分配冲突，请刷新虚拟组网状态。".into());
                }
                Action::RefreshVirtualNetworkAcl { provider } => {
                    let view = state.acl_view();
                    let id = view.resolve(*provider).ok_or("提供者不是当前网络成员。")?;
                    let remote = (Some(id) != view.resolve(None)).then_some(id);
                    state.provider_acl.begin_read(remote);
                }
                Action::SetVirtualIpRule { provider, .. }
                | Action::SetSubnetRule { provider, .. } => {
                    state.acl_view().can_save(*provider)?;
                }
                _ => {}
            }
            state.provider_acl.remote
        };
        Ok(Self {
            action,
            operation,
            updating,
            success,
            provider,
        })
    }
}

#[cfg(all(target_os = "linux", feature = "linux-gui"))]
pub(super) async fn daemon_acl(
    companion: &mut super::linux_companion::Companion,
    state: &mut Snapshot,
    action: Action,
) -> Result<(), ClientError> {
    use miocube_types::host_ipc::LocalApiRequest as Request;

    let work = VirtualWork::for_view(state, action)?;
    let scope = state.scope;
    let provider = work.provider;
    let expected = state
        .acl_view()
        .selected()
        .ok_or("提供者不是当前网络成员。")?;
    let mut exchange = async |request: Request| match companion.dispatch(scope, request).await? {
        ApiResponse::VirtualNetworkAcl { snapshot } if snapshot.provider == expected => {
            Ok(snapshot)
        }
        ApiResponse::Error { code, message } => {
            Err(ClientError::from(LocalApiError::new(code, message)))
        }
        _ => Err("后台服务未返回当前提供者的访问规则。".into()),
    };
    let write = match work.action {
        Action::RefreshVirtualNetworkAcl { .. } => Ok(()),
        Action::SetVirtualIpRule {
            peers,
            selector,
            effect,
            ..
        } => {
            apply_peer_rules(peers, async |peer| {
                exchange(Request::SetVirtualIpRule {
                    provider,
                    peer,
                    selector: selector.clone(),
                    effect,
                })
                .await
                .map(drop)
            })
            .await
        }
        Action::SetSubnetRule {
            peers,
            route_id,
            sub_prefix,
            selector,
            effect,
            ..
        } => {
            apply_peer_rules(peers, async |peer| {
                exchange(Request::SetSubnetRule {
                    provider,
                    peer,
                    route_id: route_id.clone(),
                    sub_prefix: sub_prefix.clone(),
                    selector: selector.clone(),
                    effect,
                })
                .await
                .map(drop)
            })
            .await
        }
        _ => unreachable!("only provider ACL edits"),
    };
    // Read the committed subset even when a later peer failed. The enclosing
    // refresh publishes this cache only if the daemon scope is still current.
    state.provider_acl.freshness = AclFreshness::Stale;
    let read = exchange(Request::VirtualNetworkAcl { provider })
        .await
        .map(|rules| {
            state.provider_acl.rules = Some(rules);
            state.provider_acl.freshness = AclFreshness::Current;
        });
    write?;
    if let Err(error) = read {
        return Err(if work.updating {
            format!("已{}，但重新读取访问规则失败：{error}", work.operation).into()
        } else {
            error
        });
    }
    state.message = work.success;
    Ok(())
}

impl NodeBackend<'_> {
    #[cfg(test)]
    pub(crate) async fn perform_virtual_network(
        &self,
        snapshot: &Mutex<Snapshot>,
        action: Action,
    ) -> Result<(), ClientError> {
        self.run_virtual(VirtualWork::prepare(snapshot, action)?)
            .await?
            .apply(snapshot)
    }

    async fn run_virtual(&self, work: VirtualWork) -> Result<VirtualOutcome, ClientError> {
        let VirtualWork {
            action,
            operation,
            updating,
            success,
            provider,
        } = work;
        #[cfg(target_os = "android")]
        match &action {
            Action::SetVirtualNetworkEnabled(true) => {
                let NodeBackend::Standalone(client) = self else {
                    return Err("MioCube 节点未运行。".into());
                };
                if !client.android_vpn_member() {
                    return Err("当前设备不是网络成员。".into());
                }
                let revoked = client.android_virtual_network_runtime().authorization_state
                    == miocube_types::virtual_network::VpnAuthorizationState::Revoked;
                if (revoked
                    || !tokio::task::spawn_blocking(crate::android_bridge::is_vpn_prepared)
                        .await??)
                    && !crate::android_bridge::request_vpn_consent().await?
                {
                    return Err("用户取消了 Android VPN 系统授权。".into());
                }
            }
            Action::AdvertiseSubnetRoute { .. } | Action::ReconfirmSubnetRoute { .. } => {
                let NodeBackend::Standalone(client) = self else {
                    return Err("MioCube 节点未运行。".into());
                };
                if !client.android_vpn_member() {
                    return Err("仅网络成员可宣告 Wi-Fi 网段。".into());
                }
                if !client.android_virtual_network_runtime().running {
                    return Err("请先授权并启用 Android VPN。".into());
                }
            }
            Action::AcceptSubnetRoute {
                mode: miocube_types::virtual_network::SubnetAcceptMode::BareIpv4,
                ..
            } => return Err("Android 客户端仅支持以 4via6 IPv6 方式接受子网路由。".into()),
            _ => {}
        }
        let result = match self {
            NodeBackend::Standalone(client) => {
                Box::pin(standalone_api::perform_virtual_network(client, action)).await
            }
            NodeBackend::Service(control) => {
                Box::pin(service_ipc::perform_virtual_network(*control, action)).await
            }
        };
        // Refresh even after a partial failure while applying a selector to several peers.
        let read = Box::pin(self.read_virtual_network(provider)).await;
        Ok(VirtualOutcome {
            operation,
            updating,
            success,
            result,
            read,
        })
    }
}

impl VirtualOutcome {
    fn apply(self, snapshot: &Mutex<Snapshot>) -> Result<(), ClientError> {
        let Self {
            operation,
            updating,
            success,
            result,
            read,
        } = self;
        let mut state = snapshot.lock().expect("onboarding view state");
        let current = state.provider_acl.remote == read.provider;
        let refresh = if current {
            apply_virtual_network_read(&mut state, Some(read))
        } else {
            Ok(())
        };
        if let Err(error) = result {
            if !LocalApiError::is_saved_apply_pending(error.as_ref()) {
                return Err(format!("{operation}失败：{error}").into());
            }
            // Only RPC and batch errors have already been localized.
            let notice = if error.is::<LocalApiError>() {
                error
            } else {
                pending_activation()
            };
            if refresh.is_err() {
                return Err(format!("{notice}本次刷新失败，请稍后重新读取状态。").into());
            }
            return Err(notice);
        }
        if !current {
            return Ok(());
        }
        if let Err(error) = refresh {
            return Err(if updating {
                format!("已{operation}，但重新读取虚拟组网状态失败：{error}")
            } else {
                format!("{operation}失败：{error}")
            }
            .into());
        }
        state.message = success;
        // The confirmation may already have been superseded by the read above.
        clear_obsolete_virtual_network_confirmation(&mut state);
        Ok(())
    }
}

impl Controller {
    #[cfg(any(windows, target_os = "android", test))]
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
        #[cfg(any(windows, test))]
        if let Some(enabled) = host_mute {
            self.change(|state| {
                state
                    .desktop_stream
                    .complete_host_mute(result.is_ok().then_some(enabled));
            });
        }
        #[cfg(not(any(windows, test)))]
        let _ = host_mute;
        result
    }

    #[cfg(windows)]
    async fn apply_stream_action(
        &mut self,
        action: crate::desktop_stream::Action,
    ) -> Result<(), ClientError> {
        use crate::desktop_stream::{Action, ViewerRoute};
        use miocube_types::desktop_stream::ViewerInputIntent;

        if let Action::OpenViewOnly(peer) = &action
            && !crate::notifications_v3::native_view_only_available(
                &self.state.lock().unwrap(),
                *peer,
            )
        {
            return Err("此设备当前不允许观看桌面。".into());
        }
        if let Action::OpenDisplay {
            peer,
            view_only: true,
            ..
        } = &action
            && let Ok(peer_id) = peer.parse::<miocube_types::NodeId>()
            && !crate::notifications_v3::native_view_only_available(
                &self.state.lock().unwrap(),
                peer_id,
            )
        {
            return Err("此设备当前不允许观看桌面。".into());
        }

        if let Action::UpdatePeerCaps { peer, patch } = action {
            let Some(stream) = self.desktop_stream.as_mut() else {
                return Ok(());
            };
            match stream.persist_peer_caps(&peer, patch).await {
                Ok(updated) => {
                    stream.record_action_result(&Ok(()));
                    self.change(|state| {
                        state.desktop_stream.set_peer_caps_entry(&peer, updated);
                    });
                    return Ok(());
                }
                Err(error) => {
                    let result = Err(error);
                    stream.record_action_result(&result);
                    return result;
                }
            }
        }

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
                Action::DisconnectViewer => {
                    let NodeBackend::Standalone(client) = host else {
                        unreachable!()
                    };
                    client.disconnect_desktop_stream_viewer();
                }
                action @ (Action::Open(_)
                | Action::OpenViewOnly(_)
                | Action::OpenDisplay { .. }) => {
                    let route = match &self.backend {
                        ClientBackend::Standalone => {
                            ViewerRoute::Native(self.client.as_ref().expect("checked node").clone())
                        }
                        ClientBackend::ServiceAttached { pipe_name, .. } => ViewerRoute::Pipe {
                            pipe_name: pipe_name.clone(),
                            control: Arc::clone(self.backend.require_control()?),
                        },
                    };
                    match action {
                        Action::Open(peer) => {
                            stream.open(route, peer, ViewerInputIntent::Interactive)?
                        }
                        Action::OpenViewOnly(peer) => {
                            stream.open(route, peer.to_string(), ViewerInputIntent::ViewOnly)?
                        }
                        Action::OpenDisplay {
                            peer,
                            display_index,
                            view_only,
                        } => {
                            let intent = if view_only {
                                ViewerInputIntent::ViewOnly
                            } else {
                                ViewerInputIntent::Interactive
                            };
                            stream
                                .open_display(route, peer, display_index, intent)
                                .await?;
                        }
                        _ => unreachable!(),
                    }
                }
                Action::UpdatePrefs(patch) => stream.persist_prefs(patch).await?,
                Action::UpdatePeerCaps { .. } => unreachable!("handled before command_target"),
                Action::EditPrefs(edit) => stream.persist_edit(edit).await?,
                Action::SendCtrlAltDel => stream.send_ctrl_alt_del(),
                Action::Close => stream.close().await,
            }
            Ok(())
        }
        .await;
        stream.record_action_result(&result);
        result
    }

    #[cfg(target_os = "android")]
    async fn apply_stream_action(
        &mut self,
        action: crate::desktop_stream::Action,
    ) -> Result<(), ClientError> {
        match action {
            crate::desktop_stream::Action::UpdatePrefs(patch) => {
                if let Some(store) = crate::android_stream_viewer::shared_android_prefs_store() {
                    let (_, updated) = store.apply_patch_async(patch).await?;
                    self.change(|state| state.desktop_stream.set_prefs(updated));
                } else {
                    self.change(|state| {
                        let mut next = *state.desktop_stream.prefs();
                        patch.apply(&mut next);
                        state.desktop_stream.set_prefs(next);
                    });
                }
                Ok(())
            }
            crate::desktop_stream::Action::UpdatePeerCaps { peer, patch } => {
                if let Some(store) = crate::android_stream_viewer::shared_android_prefs_store() {
                    let (_, updated) = store.apply_peer_caps_patch_async(&peer, patch).await?;
                    self.change(|state| {
                        state.desktop_stream.set_peer_caps_entry(&peer, updated);
                    });
                } else {
                    self.change(|state| {
                        let mut next = state.desktop_stream.peer_caps(&peer);
                        patch.apply(&mut next);
                        state.desktop_stream.set_peer_caps_entry(&peer, next);
                    });
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    #[cfg(all(test, not(any(windows, target_os = "android"))))]
    async fn apply_stream_action(
        &mut self,
        action: crate::desktop_stream::Action,
    ) -> Result<(), ClientError> {
        // Non-Windows tests can exercise host commands over a duplex control pipe.
        #[cfg(target_os = "linux")]
        if !self.is_service_attached()
            && let crate::desktop_stream::Action::HostEnabled(enabled) = &action
        {
            return set_linux_stream_enabled(self.client()?, *enabled).await;
        }
        if let crate::desktop_stream::Action::UpdatePeerCaps { peer, patch } = action {
            let store = miocube_native::desktop_stream::ViewerPrefsStore::open(self.base.clone());
            let (_, updated) = store.apply_peer_caps_patch_async(&peer, patch).await?;
            self.change(|state| {
                state.desktop_stream.set_peer_caps_entry(&peer, updated);
            });
            return Ok(());
        }
        if self.is_service_attached()
            && let Some(request) = stream_host_request(&action)
        {
            rpc_ok(self.backend.require_control()?.as_ref(), request).await?;
        }
        Ok(())
    }

    #[cfg(windows)]
    fn start_reconnect(&mut self) {
        let ClientBackend::ServiceAttached {
            service_name,
            pipe_name,
            control: None,
        } = &self.backend
        else {
            return;
        };
        let service_name = service_name.clone();
        let pipe_name = pipe_name.clone();
        // Owned by this epoch: retirement drops both backoff and the
        // pending handshake. No detached attempt can publish a late client.
        self.reconnect = Some(Box::pin(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                // The verified client includes Hello/Welcome in this deadline.
                if let Ok(control) = UserControlClient::connect_named_pipe_with_timeout(
                    &pipe_name,
                    &service_name,
                    Duration::from_secs(6),
                )
                .await
                {
                    return control;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }));
    }

    #[cfg(windows)]
    pub(super) async fn reconnected(&mut self, control: UserControlClient) {
        self.attach_service_control(control);
        self.change(|state| {
            state.message.clear();
            state.last_error = None;
        });
        self.start_poll().await;
    }

    async fn stop_session_work(&mut self) {
        self.advance_epoch().cancel_and_join().await;
        #[cfg(windows)]
        if let Some(job) = self.input_install.take() {
            job.abort();
            let _ = job.await;
        }
        self.clear_one_shot();
        #[cfg(any(windows, test))]
        self.shares.shutdown().await;
        #[cfg(windows)]
        if let Some(stream) = self.desktop_stream.as_mut() {
            stream.close().await;
        }
        #[cfg(any(windows, target_os = "android", test))]
        self.links.stop_probes().await;
        if let Some(sync) = self.sync_job.take() {
            sync.abort();
            let _ = sync.await;
        }
    }

    fn take_standalone_client(&mut self) -> Option<Arc<NativeClient>> {
        #[cfg(target_os = "linux")]
        super::linux_feed::retire(&self.state);
        #[cfg(any(windows, test))]
        if let Some(host) = &self.standalone_host {
            host.unpublish();
        }
        #[cfg(windows)]
        {
            let mut active = self.active_client.lock().unwrap();
            active.notifications = None;
            active.client = std::sync::Weak::new();
        }
        self.client.take()
    }

    #[cfg(any(windows, test, feature = "linux-gui"))]
    pub(super) async fn quit(&mut self) -> Result<(), ClientError> {
        if self.is_service_attached() {
            use miocube_native::windows_service::user_bridge::require_control_ack;
            let response = self
                .backend
                .require_control()?
                .call(UserControlRequest::SuspendDesktopAppsForTrayExit)
                .await;
            let rejected = response.as_ref().is_ok_and(|reply| {
                matches!(
                    reply.local_api_error_code(),
                    Some(Code::PermissionDenied | Code::Cancelled)
                )
            });
            if let Err(error) = response.map_err(Into::into).and_then(require_control_ack) {
                if rejected && !self.commands.exit_only() {
                    return Err(error.into());
                }
                #[cfg(any(windows, test))]
                self.links.stop_probes().await;
                return Err(self.pending_exit(format!("尚未确认桌面应用已清理：{error}")));
            }
        }
        if let Err(error) = self.close().await {
            // The listener has stopped and the old runtime cannot be republished.
            return Err(self.pending_exit(format!("节点已退役，清理未确认：{error}")));
        }
        Ok(())
    }

    #[cfg(any(windows, test, feature = "linux-gui"))]
    fn pending_exit(&mut self, reason: String) -> ClientError {
        self.commands.retry_exit_only();
        let message = format!("{reason}。请继续退出。");
        self.change(|state| {
            let mode = state.runtime_mode.clone();
            *state = Snapshot {
                scope: self.commands.epoch(),
                runtime_mode: mode,
                exit_pending: true,
                stage: Stage::Unavailable,
                last_error: diagnostics::record_error(message.clone()),
                message: message.clone(),
                ..Default::default()
            };
        });
        message.into()
    }

    #[cfg(any(windows, test, feature = "linux-gui"))]
    async fn close(&mut self) -> Result<(), ClientError> {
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
            return Ok(());
        }
        let pairing = if let Some(pairing) = self.pairing.take() {
            pairing.close().await.map(drop)
        } else {
            Ok(())
        };
        #[cfg(target_os = "android")]
        drop(self.take_standalone_client());
        #[cfg(not(target_os = "android"))]
        let retired = if let Some(client) = self.take_standalone_client() {
            client.retire_runtime().await
        } else {
            Ok(())
        };
        #[cfg(any(windows, test))]
        self.links.finish_log();
        drop(self.lease.take());
        #[cfg(not(target_os = "android"))]
        retired?;
        pairing?;
        Ok(())
    }

    async fn require_new(&mut self) -> Result<(), ClientError> {
        #[cfg(not(target_os = "android"))]
        if self.lease.is_none() {
            return Err("节点尚未打开".into());
        }
        if let Some(client) = self.client.clone() {
            let is_removed = client
                .membership_view(ViewScope::Host)
                .await
                .is_ok_and(|snapshot| snapshot.view.stage == MembershipStage::Removed);
            drop(client);
            if !is_removed {
                return Err("这份实验数据已经有一个网络节点".into());
            }
            self.retire_and_archive_removed_standalone().await?;
            return Ok(());
        }
        if self.path.exists() {
            #[cfg(target_os = "android")]
            let _lease = HostLease::acquire(&self.path)?;
            let is_removed = match NativeClient::open(&self.path, Ipv4Addr::UNSPECIFIED).await {
                Ok(client) => {
                    let removed = client
                        .membership_view(ViewScope::Host)
                        .await
                        .is_ok_and(|snapshot| snapshot.view.stage == MembershipStage::Removed);
                    let _ = Box::pin(client.retire_runtime()).await;
                    drop(client);
                    removed
                }
                Err(_) => false,
            };
            if !is_removed {
                return Err("这份实验数据已经有一个网络节点".into());
            }
            self.invitation = None;
            self.pending_default_files_init = false;
            self.clear_self_left();
            archive_removed_node_dir(&self.path).await?;
            self.reset_standalone_snapshot_after_archive().await;
        }
        Ok(())
    }

    async fn retire_and_archive_removed_standalone(&mut self) -> Result<(), ClientError> {
        self.invitation = None;
        self.pending_default_files_init = false;
        self.clear_self_left();
        #[cfg(not(target_os = "android"))]
        {
            let client = self.take_standalone_client();
            self.stop_session_work().await;
            if let Some(client) = client {
                let _ = Box::pin(client.retire_runtime()).await;
                drop(client);
            }
            archive_removed_node_dir(&self.path).await?;
        }
        #[cfg(target_os = "android")]
        {
            let _ = self.request_android_host(false).await;
            drop(self.take_standalone_client());
            self.stop_session_work().await;
            let _lease = HostLease::acquire(&self.path)?;
            archive_removed_node_dir(&self.path).await?;
        }
        self.reset_standalone_snapshot_after_archive().await;
        Ok(())
    }

    async fn reset_standalone_snapshot_after_archive(&mut self) {
        self.advance_epoch();
        let scope = self.commands.epoch();
        #[cfg(not(target_os = "android"))]
        {
            #[cfg(any(windows, test))]
            let seq = self.links.next_seq().await;
            let mut state = self.state.lock().expect("onboarding view state");
            #[cfg(any(windows, test))]
            self.links.refresh(&mut state.links, seq, None);
            let runtime_mode = state.runtime_mode.clone();
            #[cfg(any(windows, test))]
            let links = std::mem::take(&mut state.links);
            *state = Snapshot {
                scope,
                stage: Stage::New,
                removed_reason: RemovedReason::Unknown,
                runtime_mode,
                #[cfg(windows)]
                host_selected: true,
                #[cfg(any(windows, test))]
                links,
                ..Snapshot::default()
            };
            #[cfg(windows)]
            if let Some(stream) = &self.desktop_stream {
                stream.seed_view(&mut state.desktop_stream);
            }
        }
        #[cfg(target_os = "android")]
        {
            self.change(|state| {
                state.scope = scope;
                state.stage = Stage::New;
                state.removed_reason = RemovedReason::Unknown;
                state.network_paused = false;
                state.android_has_identity = false;
                state.devices.clear();
                state.requests.clear();
                state.code.clear();
                state.last_error = None;
                state.message.clear();
            });
        }
    }

    async fn create_standalone(
        &mut self,
        alias: Option<&DeviceAlias>,
        policy: Option<miocube_types::network_policy::NetworkAccessPolicy>,
    ) -> Result<(), ClientError> {
        self.require_new().await?;
        if self.pairing.is_some() {
            return Err("请先完成或取消配对".into());
        }
        #[cfg(target_os = "android")]
        let _lease = HostLease::acquire(&self.path)?;
        self.change(|state| state.stage = Stage::Starting);
        let result =
            NativeClient::create_named_with_policy(&self.path, Ipv4Addr::UNSPECIFIED, alias, policy)
                .await;
        if let Ok(client) = &result {
            let done = try_auto_enable_standalone_files(client, &self.path).await;
            self.pending_default_files_init = !done;
        }
        self.install(result).await?;
        #[cfg(target_os = "android")]
        self.start_android_after_onboarding(_lease).await?;
        Ok(())
    }

    async fn join_standalone(
        &mut self,
        invitation: ClientInvitation,
        alias: Option<&DeviceAlias>,
    ) -> Result<(), ClientError> {
        self.require_new().await?;
        #[cfg(target_os = "android")]
        let _lease = HostLease::acquire(&self.path)?;
        self.change(|state| {
            state.stage = Stage::Starting;
            state.code.clear();
        });
        let result =
            NativeClient::join_named(&self.path, &invitation, Ipv4Addr::UNSPECIFIED, alias).await;
        if let Ok(client) = &result {
            let done = try_auto_enable_standalone_files(client, &self.path).await;
            self.pending_default_files_init = !done;
        }
        self.install(result).await?;
        #[cfg(target_os = "android")]
        self.start_android_after_onboarding(_lease).await?;
        #[cfg(not(target_os = "android"))]
        {
            self.invitation = Some(invitation);
        }
        Ok(())
    }

    async fn pair_standalone(&mut self, alias: Option<DeviceAlias>) -> Result<String, ClientError> {
        self.require_new().await?;
        if let Some(pairing) = &self.pairing {
            return Ok(pairing.information().text()?);
        }
        #[cfg(target_os = "android")]
        let lease = HostLease::acquire(&self.path)?;
        let pairing = NativePairing::start_named(
            &self.path,
            Ipv4Addr::UNSPECIFIED,
            Default::default(),
            alias,
        )
        .await?;
        let code = pairing.information().text()?;
        self.advance_epoch();
        self.pairing = Some(pairing);
        #[cfg(target_os = "android")]
        {
            self.lease = Some(lease);
        }
        self.change(|state| {
            state.scope = self.commands.epoch();
            state.code = code.clone();
            state.stage = Stage::Pairing;
        });
        Ok(code)
    }

    fn pairing_stopped(&mut self, saved: bool, error: Option<&ClientError>) {
        self.advance_epoch();
        self.change(|state| {
            state.scope = self.commands.epoch();
            state.code.clear();
            state.stage = if saved { Stage::Down } else { Stage::New };
            state.network_paused = saved;
            state.last_error = error.and_then(|error| diagnostics::record_error(error.to_string()));
            state.message = state
                .last_error
                .as_ref()
                .map(|entry| entry.text.clone())
                .unwrap_or_default();
        });
    }

    async fn cancel_standalone_pair(&mut self) -> Result<(), ClientError> {
        if let Some(pairing) = self.pairing.take() {
            let result = pairing.close().await;
            #[cfg(target_os = "android")]
            drop(self.lease.take());
            self.pairing_stopped(
                !matches!(result, Ok(PairingProfile::Fresh)),
                result.as_ref().err(),
            );
            result?;
        }
        Ok(())
    }

    #[cfg(target_os = "android")]
    async fn start_android_after_onboarding(
        &mut self,
        lease: HostLease,
    ) -> Result<(), ClientError> {
        drop(lease);
        self.perform_network_lifecycle(true).await
    }

    async fn install(
        &mut self,
        result: Result<NativeClient, ClientError>,
    ) -> Result<(), ClientError> {
        match result {
            Ok(client) => {
                #[cfg(not(target_os = "android"))]
                {
                    self.set_client(client).await;
                    Ok(())
                }
                #[cfg(target_os = "android")]
                {
                    // Create/Join persisted the identity. Close before releasing the
                    // onboarding lease, so HostService can open the same directory.
                    Box::pin(client.close()).await
                }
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
            #[cfg(windows)]
            if self
                .service_control()
                .is_some_and(|control| control.is_closed())
            {
                self.mark_service_disconnected("后台服务连接已断开，正在重新连接。");
            }
            #[cfg(windows)]
            if self.service_control().is_none() && self.reconnect.is_none() {
                self.start_reconnect();
            }
            return;
        }
        #[cfg(target_os = "android")]
        self.refresh_android_attachment().await;
        if let Some(pairing) = NativePairing::take_completed(&mut self.pairing) {
            self.change(|state| {
                state.code.clear();
                state.stage = Stage::Starting;
            });
            let result = async {
                let (client, invitation) = pairing
                    .activate(Ipv4Addr::UNSPECIFIED, Default::default())
                    .await?;
                let files_done = try_auto_enable_standalone_files(&client, &self.path).await;
                self.pending_default_files_init = !files_done;
                #[cfg(target_os = "android")]
                {
                    drop(invitation);
                    Box::pin(client.close()).await?;
                    if let Some(lease) = self.lease.take() {
                        self.start_android_after_onboarding(lease).await?;
                    }
                }
                #[cfg(not(target_os = "android"))]
                {
                    self.set_client(client).await;
                    self.invitation = Some(invitation);
                }
                Ok::<_, ClientError>(())
            }
            .await;
            #[cfg(target_os = "android")]
            drop(self.lease.take());
            if let Err(error) = result {
                self.pairing_stopped(true, Some(&error));
                return;
            }
            self.change(|state| {
                state.stage = Stage::Contacting;
                state.last_error = None;
                state.network_paused = false;
            });
        }
        let Some(client) = &self.client else { return };
        let status = client.status().await;
        // A restored identity is qualified by its live NativeClient runtime,
        // not by an ordinary invitation or the standalone guest retry below.
        if status.membership_ended || status.manual_rejected || !status.replacement_ready {
            return;
        }
        if self.pending_default_files_init && status.member_ready() {
            self.pending_default_files_init = false;
            let _ = try_auto_enable_standalone_files(client, &self.path).await;
        }
        #[cfg(windows)]
        if status.member_ready() {
            if self
                .input_install
                .as_ref()
                .is_some_and(|job| job.is_finished())
            {
                let job = self.input_install.take().unwrap();
                self.desktop_input_error = !job.await.unwrap_or(false);
            }
            if self.input_install.is_none()
                && (!client.desktop_input_status().capable || self.desktop_input_error)
            {
                let client = client.clone();
                // NativeClient owns the blocking startup and installation guard.
                self.input_install = Some(tokio::spawn(async move {
                    client.install_desktop_input().await.is_ok()
                }));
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
                        let mut retry = Duration::from_secs(8);
                        loop {
                            if client.status().await.membership_ended {
                                break;
                            }
                            let result = tokio::time::timeout(
                                Duration::from_secs(12),
                                client.sync_services(contact.clone()),
                            )
                            .await;
                            let delay = if matches!(result, Ok(Ok(_))) {
                                retry = Duration::from_secs(8);
                                Duration::from_secs(8)
                            } else {
                                let delay = retry;
                                retry = (retry * 2).min(Duration::from_secs(60));
                                delay
                            };
                            tokio::time::sleep(delay).await;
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
    pub(super) fn can_park_presentation(&self) -> bool {
        self.is_service_attached() && self.state.lock().unwrap().stage == Stage::Ready
    }

    #[cfg(windows)]
    pub(super) fn viewer_active(&self) -> bool {
        self.desktop_stream
            .as_ref()
            .is_some_and(|stream| stream.viewer_active())
    }

    #[cfg(windows)]
    pub(super) async fn refresh_stream(&mut self) {
        if self.is_service_attached() {
            if let Some(stream) = self.desktop_stream.as_mut() {
                let mut view = self.state.lock().unwrap().desktop_stream.clone();
                stream.refresh_playback(&mut view).await;
                self.change(|state| state.desktop_stream = view);
            }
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
        #[cfg(target_os = "android")]
        self.refresh_android_attachment().await;
        self.refresh_inventory().await;
    }

    pub(super) async fn refresh_inventory(&mut self) {
        if self.is_service_attached() {
            self.start_poll().await;
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let snapshot = match client.membership_view(ViewScope::Host).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.change(|state| {
                    state.last_error = diagnostics::record_error(error.to_string())
                });
                return;
            }
        };
        let holds_genesis = snapshot.holds_genesis;
        let view = snapshot.view;
        let node_stage = membership_stage(view.stage);
        let guest_mode = matches!(node_stage, ServiceNodeStage::Guest(_));
        let stage = stage_from_service_dto(node_stage);
        let membership = view.host_snapshot(true, |_| false);
        let administrator = membership.administrator;
        let (devices, requests) = membership_rows(&membership.devices, &membership.requests);
        let clipboard = if stage == Stage::Ready {
            read_clipboard(&client, &devices)
                .await
                .ok()
                .map(crate::clipboard::Panel::from_snapshot)
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        if stage != Stage::Ready || guest_mode {
            super::linux_feed::retire(&self.state);
        } else if let Some((desktop, mount)) = super::linux_feed::probe(&self.state).await
            && let Ok(session) =
                super::linux_companion::standalone_notifications(&client, desktop).await
        {
            super::linux_feed::attach(mount, session);
        }
        self.refresh_precodes(stage == Stage::Ready && !guest_mode);
        let host_features = if stage == Stage::Ready {
            Some(
                host_features::read_host_features(&client, true, standalone_stream_supported())
                    .await,
            )
        } else {
            None
        };
        let refresh_vn = {
            let state = self.state.lock().expect("onboarding view state");
            state.scope != self.commands.epoch()
                || state.devices != devices
                || state.administrator != administrator
                || needs_virtual_refresh(&state)
        };
        let virtual_network = if stage == Stage::Ready
            && !guest_mode
            && refresh_vn
            && devices.iter().any(|device| device.own)
        {
            let provider = self
                .state
                .lock()
                .expect("onboarding view state")
                .provider_acl
                .remote;
            let provider = retained_acl_target(
                provider,
                devices.iter().filter(|d| !d.own).map(|d| d.id.as_str()),
            );
            Some(Box::pin(NodeBackend::Standalone(&client).read_virtual_network(provider)).await)
        } else {
            None
        };
        #[cfg(all(not(target_os = "android"), any(windows, test)))]
        let mut files = if stage == Stage::Ready {
            self.shares.read(&client, &devices).await
        } else {
            Default::default()
        };
        #[cfg(target_os = "android")]
        let (mut files, downloads_export) = if stage == Stage::Ready || guest_mode {
            let inventory = read_file_inventory(&client, &devices).await;
            let exports = crate::android_bridge::downloads_export_snapshot_for(&inventory.tasks);
            (self.android_files.snapshot(None, inventory), exports)
        } else {
            Default::default()
        };
        #[cfg(any(windows, target_os = "android", test))]
        let (links_seq, links) = if stage == Stage::Ready {
            let sequence = self.links.sequence();
            let mut seq = sequence.lock().await;
            let links = client.member_links().await;
            *seq += 1;
            (*seq, Some(links))
        } else {
            (self.links.next_seq().await, None)
        };
        #[cfg(target_os = "android")]
        if !crate::android_bridge::android_host_snapshot()
            .client
            .is_some_and(|current| Arc::ptr_eq(&client, &current))
        {
            self.refresh_android_attachment().await;
            return;
        }
        let removed_reason = if stage == Stage::Removed {
            self.resolved_removed_reason()
        } else {
            if matches!(stage, Stage::Ready | Stage::Recovery)
                && devices.iter().any(|device| device.own)
            {
                self.clear_self_left();
            }
            RemovedReason::Unknown
        };
        let mut host_features = host_features;
        let web_origins = host_features
            .as_ref()
            .filter(|f| !f.web_origins.is_empty())
            .map(|f| f.web_origins.clone())
            .unwrap_or_else(|| client.web_origins());
        let web_trust_roots_pem = host_features
            .as_ref()
            .filter(|f| !f.web_trust_roots_pem.is_empty())
            .map(|f| f.web_trust_roots_pem.clone())
            .unwrap_or_else(|| client.web_trust_roots_pem());
        let terminal_provider = host_features
            .as_ref()
            .and_then(|f| f.terminal_provider.clone())
            .or_else(|| Some(client.terminal_provider_config()));
        if let Some(features) = host_features.as_mut() {
            if features.web_origins.is_empty() {
                features.web_origins = web_origins.clone();
            }
            if features.web_trust_roots_pem.is_empty() {
                features.web_trust_roots_pem = web_trust_roots_pem.clone();
            }
            if features.terminal_provider.is_none() {
                features.terminal_provider = terminal_provider.clone();
            }
        }
        let mut state = self.state.lock().expect("onboarding view state");
        state.scope = self.commands.epoch();
        state.removed_reason = removed_reason;
        state.network_paused = false;
        state.guest_mode = guest_mode;
        state.host_features = host_features;
        state.web_origins = web_origins;
        state.web_trust_roots_pem = web_trust_roots_pem;
        state.terminal_provider = terminal_provider;
        state.notifications = client.notification_status();
        #[cfg(target_os = "android")]
        {
            state.recovery_exported = snapshot.recovery_exported == Some(true);
        }
        if stage != Stage::Ready {
            clear_one_shot(&mut state);
        }
        UiSnapshot {
            stage,
            devices,
            requests,
            display_name: snapshot.display_name,
            has_device_alias: snapshot.has_device_alias,
            administrator,
            holds_genesis,
            clipboard,
        }
        .apply(&mut state);
        if virtual_network.is_some() || state.virtual_network_member().is_err() {
            let _ = apply_virtual_network_read(&mut state, virtual_network);
        }
        #[cfg(target_os = "android")]
        {
            state.downloads_export = downloads_export;
        }
        #[cfg(any(windows, target_os = "android", test))]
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
        #[cfg(any(windows, target_os = "android", test))]
        self.links.refresh(&mut state.links, links_seq, links);
    }

    async fn start_poll(&mut self) {
        if self.poll.request.is_some() {
            return;
        }
        let Some(control) = self.service_control() else {
            return;
        };
        self.poll.stale = false;
        #[cfg(windows)]
        {
            self.poll.input_revision = self.active_client.lock().unwrap().input_revision;
        }
        let provider = self
            .state
            .lock()
            .expect("onboarding view state")
            .provider_acl
            .remote;
        let identity = self.service_identity.clone();
        let state = self.state.clone();
        self.poll.request = Some(Box::pin(async move {
            let (response, sample) = sampled_snapshot(&control).await?;
            let virtual_network = match &response {
                UserControlResponse::UiSnapshot { snapshot }
                    if snapshot.stage == ServiceNodeStage::Ready
                        && snapshot.devices.iter().any(|device| device.current)
                        && {
                            let state = state.lock().expect("onboarding view state");
                            needs_virtual_refresh(&state)
                                || identity.as_ref().is_none_or(|old| {
                                    !old.continues(&ServiceIdentity::observed(snapshot))
                                })
                                || !state
                                    .devices
                                    .iter()
                                    .map(|d| (&d.id, d.own))
                                    .eq(snapshot.devices.iter().map(|d| (&d.id, d.current)))
                        } =>
                {
                    let provider = retained_acl_target(
                        provider,
                        snapshot
                            .devices
                            .iter()
                            .filter(|d| !d.current)
                            .map(|d| d.id.as_str()),
                    );
                    Some(
                        NodeBackend::Service(control.as_ref())
                            .read_virtual_network(provider)
                            .await,
                    )
                }
                _ => None,
            };
            Ok((response, virtual_network, sample))
        }));
    }

    pub(super) async fn finish_poll(&mut self, response: SnapshotResponse) {
        self.poll.request = None;
        let stale = self.poll.stale;
        #[cfg(windows)]
        let stale =
            stale || self.poll.input_revision != self.active_client.lock().unwrap().input_revision;
        let (snapshot, virtual_network, sample) = match response {
            Ok(_) | Err(IpcError::Timeout(_)) if stale => {
                self.start_poll().await;
                return;
            }
            Ok((UserControlResponse::UiSnapshot { snapshot }, virtual_network, sample)) => {
                (snapshot, virtual_network, sample)
            }
            Ok((UserControlResponse::Error { message }, _, _)) => {
                self.change(|state| {
                    state.provider_acl.freshness = AclFreshness::Stale;
                    let recorded = diagnostics::record_error(message);
                    state.message = recorded
                        .as_ref()
                        .map(|entry| entry.text.clone())
                        .unwrap_or_default();
                    state.last_error = recorded;
                });
                return;
            }
            Ok(_) => {
                self.change(|state| state.provider_acl.freshness = AclFreshness::Stale);
                return;
            }
            Err(IpcError::Timeout(detail)) => {
                self.change(|state| {
                    state.provider_acl.freshness = AclFreshness::Stale;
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
        self.apply_service_snapshot(*snapshot, virtual_network, sample)
            .await;
    }

    async fn apply_service_snapshot(
        &mut self,
        snapshot: ServiceUiSnapshot,
        virtual_network: Option<VirtualNetworkRead>,
        sample: Option<u64>,
    ) {
        let identity = ServiceIdentity::observed(&snapshot);
        if self
            .service_identity
            .as_ref()
            .is_some_and(|old| !old.continues(&identity))
        {
            self.advance_epoch();
        }
        #[cfg(any(windows, test))]
        if self.service_identity.is_none() {
            self.links.stop_probes().await;
            self.change(|state| state.links = Default::default());
        }
        self.run_id = identity.run;
        self.service_identity = Some(identity);
        let mut stage = stage_from_service_dto(snapshot.stage);
        if self.service_join_cancelled {
            if matches!(stage, Stage::Contacting | Stage::AwaitingApproval) {
                stage = Stage::New;
            } else {
                self.service_join_cancelled = false;
            }
        }
        let guest_mode = matches!(snapshot.stage, ServiceNodeStage::Guest(_));
        self.refresh_precodes(stage == Stage::Ready && !guest_mode);
        let (devices, requests) = membership_rows(&snapshot.devices, &snapshot.requests);
        let removed_reason = if stage == Stage::Removed {
            self.resolved_removed_reason()
        } else {
            if matches!(stage, Stage::Ready | Stage::Recovery)
                && devices.iter().any(|device| device.own)
            {
                self.clear_self_left();
            }
            RemovedReason::Unknown
        };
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
        #[cfg(not(any(windows, test)))]
        let _ = sample;
        #[cfg(any(windows, test))]
        let links = if stage == Stage::Ready && sample.is_some() && self.run_id.is_some() {
            snapshot
                .links
                .and_then(|dto| MemberLinks::try_from(dto).ok())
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
        state.scope = self.commands.epoch();
        state.removed_reason = removed_reason;
        state.runtime_mode = RuntimeMode::ServiceAttached {
            service_name,
            pipe_connected: true,
            agent_active: snapshot.runtime.agent_connected,
            agent_session_id: snapshot.runtime.agent_session_id,
        };
        if state.service_access_tier != snapshot.runtime.caller_access_tier
            || state.administrator != snapshot.administrator
        {
            let _ = apply_virtual_network_read(&mut state, None);
        }
        state.service_access_tier = snapshot.runtime.caller_access_tier;
        state.network_paused = snapshot.stage == ServiceNodeStage::Paused;
        state.guest_mode = guest_mode;
        state.web_origins = snapshot
            .runtime
            .features
            .as_ref()
            .map(|f| f.web_origins.clone())
            .unwrap_or_default();
        state.web_trust_roots_pem = snapshot
            .runtime
            .features
            .as_ref()
            .map(|f| f.web_trust_roots_pem.clone())
            .unwrap_or_default();
        state.terminal_provider = snapshot
            .runtime
            .features
            .as_ref()
            .and_then(|f| f.terminal_provider.clone());
        state.host_features = snapshot.runtime.features;
        state.notifications = snapshot.notifications;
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
        if virtual_network.is_some() || state.virtual_network_member().is_err() {
            let _ = apply_virtual_network_read(&mut state, virtual_network);
        }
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
            use miocube_types::host_ipc::LinkLogWriterState;
            let status = snapshot.runtime.link_log;
            let access = status
                .readable_path
                .as_deref()
                .and_then(links::log_basename)
                .map(links::LogAccess::Redacted);
            let error = match status.writer {
                LinkLogWriterState::Failed { error } => Some(error),
                LinkLogWriterState::Stopped => Some("写入已结束。".into()),
                LinkLogWriterState::Recording | LinkLogWriterState::Inactive => None,
            };
            state.links.set_log_status(access, error);
            self.links
                .refresh(&mut state.links, sample.unwrap_or_default(), links);
        }
    }
}

fn needs_virtual_refresh(state: &Snapshot) -> bool {
    // Prime the device address column once on admission. An unavailable
    // driver is not a reason to retry on every hidden-panel inventory tick.
    state.virtual_network_member().is_err()
        || super::VN_VISIBLE.load(std::sync::atomic::Ordering::Acquire)
            && state.virtual_network.as_ref().is_some_and(|vn| vn.enabled)
}

fn retained_acl_target<'a>(
    selected: Option<VerifyingKeyId>,
    mut remote_members: impl Iterator<Item = &'a str>,
) -> Option<VerifyingKeyId> {
    selected.filter(|id| remote_members.any(|member| virtual_network_key(member).ok() == Some(*id)))
}

pub(crate) fn apply_virtual_network_read(
    state: &mut Snapshot,
    read: Option<VirtualNetworkRead>,
) -> Result<(), ClientError> {
    let read = read.filter(|_| state.virtual_network_member().is_ok());
    #[cfg(target_os = "android")]
    {
        state.wifi_selection = read.as_ref().and_then(|read| read.wifi_selection);
    }
    let Some(read) = read else {
        state.conflict_page = None;
        state.virtual_network = None;
        #[cfg(any(target_os = "android", test))]
        {
            state.virtual_network_runtime = None;
        }
        state.provider_acl = Default::default();
        state.virtual_network_stale = false;
        clear_obsolete_virtual_network_confirmation(state);
        return Ok(());
    };
    #[cfg(any(target_os = "android", test))]
    {
        state.virtual_network_runtime = read.runtime;
    }
    state.virtual_network_stale = read.status.is_err();
    let status = read
        .status
        .map(|status| state.virtual_network = Some(status));
    clear_obsolete_virtual_network_confirmation(state);
    let expected = state.acl_view().resolve(read.provider);
    let acl = read.acl.and_then(|rules| {
        if Some(rules.provider) == expected {
            Ok(rules)
        } else {
            Err("读取的访问规则不属于当前提供者。".into())
        }
    });
    let cache = &mut state.provider_acl;
    cache.begin_read(read.provider);
    cache.freshness = if acl.is_ok() {
        AclFreshness::Current
    } else {
        AclFreshness::Stale
    };
    let acl = acl.map(|rules| cache.rules = Some(rules));
    status.and(acl)
}

fn clear_obsolete_virtual_network_confirmation(state: &mut Snapshot) {
    let enabled = state.virtual_network.as_ref().map(|status| status.enabled);
    #[cfg(any(target_os = "android", test))]
    let revoked = state
        .virtual_network_runtime
        .as_ref()
        .is_some_and(|runtime| {
            runtime.authorization_state
                == miocube_types::virtual_network::VpnAuthorizationState::Revoked
        });
    #[cfg(not(any(target_os = "android", test)))]
    let revoked = false;
    let obsolete = match state.message.as_str() {
        VIRTUAL_NETWORK_ENABLED => revoked || enabled != Some(true),
        VIRTUAL_NETWORK_DISABLED => {
            !revoked && !state.virtual_network_stale && enabled == Some(true)
        }
        _ => false,
    };
    if obsolete {
        state.message.clear();
    }
}

#[cfg(not(target_os = "android"))]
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
) -> Result<String, ClientError> {
    let proposal = client.propose_device_operation(action, id.parse()?).await?;
    let id = proposal["operation"]["id"].as_str().ok_or("缺少操作标识")?;
    let operation = id.parse()?;
    if proposal["requires_genesis"] == false {
        client.execute_device_operation(operation).await?;
    } else if host_features::confirmation_routes(client, id.parse()?)
        .await?
        .confirm_here
    {
        client.confirm_device_operation(operation).await?;
    } else {
        return Ok(format!(
            "提案 {id} 已保存，请选择保管创世凭证的成员逐项确认。"
        ));
    }
    Ok("已保存这次设备权限变更。".into())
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
        Action::DisconnectViewer => Some(UserControlRequest::DisconnectDesktopStreamViewer),
        // This is a host preference, never a companion ViewerPrefsStore write.
        Action::UpdatePrefs(ViewerPrefsPatch::HostMuteEnabled(enabled)) => {
            Some(UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled: *enabled })
        }
        _ => None,
    }
}

#[cfg(windows)]
fn stream_host_status(
    host: miocube_native::desktop_stream::DesktopStreamStatus,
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

fn guest_page(phase: GuestPhase) -> Stage {
    match phase {
        GuestPhase::Pending => Stage::Contacting,
        GuestPhase::Active => Stage::Ready,
        GuestPhase::Ended | GuestPhase::Expired => Stage::GuestEnded,
    }
}

fn stage_from_service_dto(stage: ServiceNodeStage) -> Stage {
    match stage {
        ServiceNodeStage::Guest(phase) => guest_page(phase),
        ServiceNodeStage::New => Stage::New,
        ServiceNodeStage::Starting => Stage::Starting,
        ServiceNodeStage::Pairing => Stage::Pairing,
        ServiceNodeStage::Contacting => Stage::Contacting,
        ServiceNodeStage::WaitingApproval => Stage::AwaitingApproval,
        ServiceNodeStage::Joining => Stage::Saving,
        ServiceNodeStage::Rejected => Stage::Rejected,
        ServiceNodeStage::Removed => Stage::Removed,
        ServiceNodeStage::RestoringAuthorization => Stage::RestoringAuthorization,
        ServiceNodeStage::RecoveryRequired => Stage::Recovery,
        ServiceNodeStage::Ready => Stage::Ready,
        ServiceNodeStage::Paused => Stage::Down,
    }
}

#[cfg(test)]
pub(crate) fn stage_from_status(status: &ClientStatus) -> Stage {
    stage_from_service_dto(membership_stage(status.stage_facts(None).stage()))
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_os = "android"))]
    use miocube_types::desktop_stream::CtrlAltDelOutcome;

    #[cfg(not(target_os = "android"))]
    struct NoopSas;

    #[cfg(not(target_os = "android"))]
    impl miocube_native::desktop_stream::SasDispatcher for NoopSas {
        fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
            (CtrlAltDelOutcome::Unavailable, None)
        }
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn standalone_restored_admin_projects_only_actionable_requests() -> Result<(), ClientError>
    {
        use miocube_native::{
            native_network::NativeNetwork, resources::ResourceConfig, service_policy::now,
        };
        use miocube_types::device::DeviceAction;

        let base =
            std::env::temp_dir().join(format!("miocube-restored-admin-{}", std::process::id()));
        std::fs::create_dir(&base)?;
        let resources = ResourceConfig {
            replacement: Some(Vec::new()),
            ..Default::default()
        };
        let source = base.join("source");
        let owner =
            NativeClient::create_with_resources(&source, Ipv4Addr::LOCALHOST, resources.clone())
                .await?;
        owner.export_recovery_card(Some("test passphrase")).await?;
        owner.acknowledge_recovery_saved().await?;
        let precode = owner.issue_precode(now() + 300, Some(1)).await?;
        let peer = NativeClient::join_with_resources(
            base.join("peer"),
            &precode,
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await?;
        assert_eq!(
            peer.request_admission(&precode).await?,
            AdmissionStage::Complete
        );
        let invitation = owner.invitation().await?;
        let applicant = NativeClient::join_with_resources(
            base.join("applicant"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            resources,
        )
        .await?;
        assert_eq!(
            applicant.request_admission(&invitation).await?,
            AdmissionStage::AwaitingApproval
        );
        let request = owner.requests().await?.pop().unwrap();
        assert_eq!(request.applicant, applicant.status().await.node.node_id);
        applicant.close().await?;
        owner.close().await?;

        let path = base.join("node");
        NativeNetwork::open(&source)
            .await?
            .create_backup(&path)
            .await?;
        let copy = Arc::new(NativeClient::open(&path, Ipv4Addr::LOCALHOST).await?);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let mut controller = Controller::new(
            base.clone(),
            WorkerOptions::default(),
            state.clone(),
            #[cfg(windows)]
            ActiveClient::default(),
            tx,
        );
        controller.attach_client(copy.clone());
        controller.refresh().await;
        {
            let waiting = state.lock().unwrap();
            assert_eq!(waiting.stage, Stage::RestoringAuthorization);
            assert!(waiting.administrator && waiting.holds_genesis);
            assert!(waiting.requests.is_empty());
            assert!(waiting.host_features.is_none());
        }
        copy.complete_node_replacement(peer.address()).await?;
        controller.refresh().await;
        {
            let ready = state.lock().unwrap();
            assert_eq!(ready.stage, Stage::Ready);
            assert_eq!(ready.requests.len(), 1);
            assert_eq!(ready.requests[0].applicant, request.applicant.to_string());
            assert_eq!(
                ready.requests[0].id,
                miocube_native::windows_service::user_protocol::format_admission_request_id(
                    &request
                )
            );
        }
        let local = copy.status().await.node.node_id;
        let leave = copy
            .propose_device_operation(DeviceAction::Leave, local)
            .await?;
        copy.confirm_device_operation(serde_json::from_value(leave["operation"]["id"].clone())?)
            .await?;
        drop(copy);
        controller.retire_waiters().cancel_and_join().await;
        let copy = controller.take_standalone_client().unwrap();
        Arc::into_inner(copy).unwrap().close().await?;
        let removed = base.join("removed");
        NativeNetwork::open(path)
            .await?
            .create_backup(&removed)
            .await?;
        let client = NativeClient::open(removed, Ipv4Addr::LOCALHOST).await?;
        assert!(!client.status().await.replacement_ready);
        controller.attach_client(Arc::new(client));
        controller.refresh().await;
        {
            let ended = state.lock().unwrap();
            assert_eq!(ended.stage, Stage::Removed);
            assert!(ended.requests.is_empty());
        }
        let client = controller.take_standalone_client().unwrap();
        Arc::into_inner(client).unwrap().close().await?;
        peer.close().await?;
        std::fs::remove_dir_all(base)?;
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn manual_join_snapshots_follow_delivery_of_the_same_request() {
        use miocube_native::{
            admission_progress::ApplicationProgress,
            resources::{ResourceConfig, ResourceTable},
            windows_service::{
                AgentBridgeHub,
                config::ServiceConfig,
                leases::LeaseRegistry,
                user_bridge::{
                    ServiceLinkLog, UserBridgeCancellationToken as CancellationToken, UserBridgeHub,
                },
            },
        };

        async fn assert_snapshots(
            standalone: &mut Controller,
            control: &UserControlClient,
            stage: Stage,
            wire_stage: ServiceNodeStage,
        ) {
            standalone.refresh().await;
            assert_eq!(standalone.state.lock().unwrap().stage, stage);
            #[allow(unused_mut)]
    let mut response = control
                .call(UserControlRequest::GetUiSnapshot)
                .await
                .unwrap();
            let UserControlResponse::UiSnapshot { snapshot } = response else {
                panic!("unexpected GetUiSnapshot response: {response:?}");
            };
            assert_eq!(snapshot.stage, wire_stage);
            assert_eq!(stage_from_service_dto(snapshot.stage), stage);
        }

        let base = std::env::temp_dir().join(format!("miocube-manual-join-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        let resources = ResourceConfig::with_defaults(ResourceTable {
            revision: 2,
            resources: Vec::new(),
        });
        let provider = NativeClient::create_with_resources(
            base.join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card(Some("test passphrase"))
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let invitation = provider.invitation().await.unwrap();
        let applicant = Arc::new(
            NativeClient::join_with_resources(
                base.join("node"),
                &invitation,
                Ipv4Addr::LOCALHOST,
                resources,
            )
            .await
            .unwrap(),
        );
        let provider = Arc::new(provider);
        let (selection_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = || {
            Controller::new(
                base.clone(),
                WorkerOptions::default(),
                Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(windows)]
                ActiveClient::default(),
                selection_tx.clone(),
            )
        };
        let mut standalone = controller();
        standalone.attach_client(applicant.clone());

        // Drive admission explicitly so the service retry loop cannot advance between reads.
        let service = |name: &str| {
            let node_work = CancellationToken::new();
            node_work.cancel();
            UserBridgeHub::with_service_node_host(
                ServiceConfig::new(Some(name.into()), Some(base.clone())).unwrap(),
                AgentBridgeHub::new(Arc::new(NoopSas)),
                LeaseRegistry::new(),
                ServiceLinkLog::Inactive,
                node_work,
            )
        };
        let hub = service("MioCubeJoinTest");
        let host = hub.service_node_host().unwrap();
        host.set_external_client(Some(applicant.clone())).await;
        let conn = CancellationToken::new();
        let (control, server) = hub
            .connect_control_duplex(5102, 1, conn.clone())
            .await
            .unwrap();

        applicant.set_device_display_name("Laptop").await.unwrap();
        let created = applicant.admission_attempt().await.unwrap().unwrap();
        assert_eq!(created.progress, ApplicationProgress::Created);
        assert_snapshots(
            &mut standalone,
            &control,
            Stage::Contacting,
            ServiceNodeStage::Contacting,
        )
        .await;

        assert_eq!(
            applicant.request_admission(&invitation).await.unwrap(),
            AdmissionStage::AwaitingApproval
        );
        let delivered = applicant.admission_attempt().await.unwrap().unwrap();
        assert_eq!(delivered.request_id, created.request_id);
        assert_eq!(delivered.progress, ApplicationProgress::Delivered);
        assert_snapshots(
            &mut standalone,
            &control,
            Stage::AwaitingApproval,
            ServiceNodeStage::WaitingApproval,
        )
        .await;

        let request = provider.requests().await.unwrap().pop().unwrap();
        assert_eq!(request.request_id, created.request_id);
        // Observe the same provider through independent standalone and Conn #1 reads.
        let provider_hub = service("MioCubeProviderTest");
        let provider_host = provider_hub.service_node_host().unwrap();
        let mut direct = controller();
        direct.path = base.join("provider");
        direct.attach_client(provider.clone());
        let mut attached = controller();
        provider_host
            .set_external_client(Some(provider.clone()))
            .await;
        let (provider_control, provider_server) = provider_hub
            .connect_control_duplex(5103, 1, conn.clone())
            .await
            .unwrap();
        let applicant_id = applicant.status().await.node.node_id.to_string();
        let original_id =
            miocube_native::windows_service::user_protocol::format_admission_request_id(&request);
        let mut last_sample = 0;
        for name in ["Laptop", "Laptop renamed"] {
            if name != "Laptop" {
                applicant.set_device_display_name(name).await.unwrap();
                assert_eq!(
                    applicant.request_admission(&invitation).await.unwrap(),
                    AdmissionStage::AwaitingApproval
                );
            }
            direct.refresh().await;
            let (response, sample) = sampled_snapshot(&provider_control).await.unwrap();
            assert!(sample.unwrap() > last_sample);
            last_sample = sample.unwrap();
            let UserControlResponse::UiSnapshot { snapshot } = response else {
                panic!("unexpected provider response: {response:?}");
            };
            assert_eq!(snapshot.stage, ServiceNodeStage::Ready);
            attached
                .apply_service_snapshot(*snapshot, None, sample)
                .await;
            let direct = direct.state.lock().unwrap();
            let attached = attached.state.lock().unwrap();
            assert_eq!(direct.runtime_mode, RuntimeMode::Standalone);
            assert!(attached.runtime_mode.is_service_attached());
            assert_eq!(direct.stage, Stage::Ready);
            assert_eq!(attached.stage, direct.stage);
            assert!(direct.administrator && attached.administrator);
            assert_eq!(direct.devices, attached.devices);
            assert!(
                direct
                    .devices
                    .iter()
                    .all(|member| member.id != applicant_id)
            );
            for state in [&*direct, &*attached] {
                let [pending] = state.requests.as_slice() else {
                    panic!("expected exactly one pending device");
                };
                assert_eq!(pending.applicant, applicant_id);
                assert_eq!(pending.id, original_id);
                assert_eq!(pending.display_name.as_deref(), Some(name));
            }
        }
        let approved = provider.approve(&request).await.unwrap();
        assert_eq!(approved, AdmissionStage::Approved);
        // Approved is a provider result; the applicant sees PendingMaterials on receipt.
        assert_eq!(
            crate::node::stage_from_status(&ClientStatus {
                admission: approved,
                ..applicant.status().await
            }),
            Stage::Saving
        );
        assert_eq!(
            applicant.receive_authorization(&invitation).await.unwrap(),
            AdmissionStage::PendingMaterials
        );
        assert_snapshots(
            &mut standalone,
            &control,
            Stage::Saving,
            ServiceNodeStage::Joining,
        )
        .await;

        assert_eq!(
            applicant.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        assert_snapshots(
            &mut standalone,
            &control,
            Stage::Ready,
            ServiceNodeStage::Ready,
        )
        .await;

        conn.cancel();
        server.await.unwrap().unwrap();
        provider_server.await.unwrap().unwrap();
        drop(standalone);
        drop(direct);
        drop(applicant);
        drop(provider);
        host.shutdown().await;
        provider_host.shutdown().await;
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn virtual_network_ipc_targets_edits_and_rereads_pending_changes() {
        use miocube_types::{
            host_ipc::HostControlCall,
            virtual_network::{VirtualNetworkProto, VirtualNetworkSelectorDto},
        };
        use serde_json::json;

        #[derive(Default)]
        struct RecordingControl(Mutex<Vec<UserControlRequest>>);

        impl HostControl for RecordingControl {
            fn call(&self, request: UserControlRequest) -> HostControlCall<'_> {
                let reply = match &request {
                    UserControlRequest::SetVirtualNetworkPool { .. } => {
                        UserControlResponse::CodedError {
                            code: "saved_apply_pending".into(),
                            message: "private driver detail".into(),
                        }
                    }
                    UserControlRequest::VirtualNetworkStatus
                    | UserControlRequest::VirtualNetworkAcl { .. } => UserControlResponse::Error {
                        message: "read interrupted".into(),
                    },
                    _ => UserControlResponse::Ok,
                };
                self.0.lock().unwrap().push(request);
                Box::pin(async move { Ok(reply) })
            }

            fn try_force_release_desktop_input(&self) -> bool {
                false
            }
        }

        let control = RecordingControl::default();
        let offer_id = DigestId::from_bytes([7; 32]);
        let provider = VerifyingKeyId::from_bytes([1; 32]);
        let peer = VerifyingKeyId::from_bytes([2; 32]);
        let selector = VirtualNetworkSelectorDto {
            proto: Some(VirtualNetworkProto::Tcp),
            port_start: Some(443),
            port_end: Some(443),
        };
        for action in [
            Action::ApproveSubnetRoute {
                offer_id,
                provider: None,
                route_id: None,
                priority: None,
                initial_rules: vec![],
            },
            Action::SetSubnetRule {
                provider: Some(provider),
                route_id: "office".into(),
                peers: vec![peer],
                sub_prefix: Some("192.168.10.0/25".into()),
                selector: selector.clone(),
                effect: None,
            },
            Action::AcceptSubnetRoute {
                route_id: "office".into(),
                mode: miocube_types::virtual_network::SubnetAcceptMode::Via6,
                preferred_provider: None,
            },
        ] {
            service_ipc::perform_virtual_network(&control, action)
                .await
                .unwrap();
        }
        let requests: Vec<_> = std::mem::take(&mut *control.0.lock().unwrap())
            .into_iter()
            .map(|request| serde_json::to_value(request).unwrap())
            .collect();
        assert_eq!(
            requests,
            [
                json!({"op": "approve_subnet_route", "offer_id": offer_id, "route_id": null, "priority": null}),
                json!({"op": "set_subnet_rule", "provider": provider, "route_id": "office",
                "peer": peer, "sub_prefix": "192.168.10.0/25", "selector": selector, "effect": null}),
                json!({"op": "accept_subnet_route", "route_id": "office", "enabled": true, "via6": true}),
            ]
        );

        let state = Mutex::new(Snapshot {
            stage: Stage::Ready,
            devices: vec![Device {
                id: provider.to_string(),
                display_name: None,
                own: true,
                administrator: true,
            }],
            ..Default::default()
        });
        let error = NodeBackend::Service(&control)
            .perform_virtual_network(
                &state,
                Action::SetVirtualNetworkPool {
                    ipv4_cidr: "100.80.0.0/16".into(),
                    ipv6_ula: None,
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.starts_with(SAVED_APPLY_PENDING));
        assert!(!error.contains("private driver detail"));
        let state = state.lock().unwrap();
        assert!(state.virtual_network_stale);
        assert!(state.provider_acl.freshness == AclFreshness::Stale);
        use UserControlRequest::{SetVirtualNetworkPool, VirtualNetworkAcl, VirtualNetworkStatus};
        let calls = control.0.into_inner().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(matches!(calls[0], SetVirtualNetworkPool { .. }));
        assert!(calls.iter().any(|r| matches!(r, VirtualNetworkStatus)));
        assert!(
            calls
                .iter()
                .any(|r| matches!(r, VirtualNetworkAcl { provider: None }))
        );
    }

    #[cfg(target_os = "android")]
    #[tokio::test]
    async fn android_onboarding_releases_the_lease_before_service_start() {
        let base = std::env::temp_dir().join(format!(
            "miocube-nsh-android-onboarding-{}",
            std::process::id()
        ));
        let (selection_tx, _selection_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut node = Controller::new(
            base.clone(),
            WorkerOptions::default(),
            Arc::new(Mutex::new(Snapshot::default())),
            selection_tx,
        );
        node.open().await.unwrap();
        assert_eq!(node.state.lock().unwrap().stage, Stage::New);
        assert!(node.lease.is_none());

        node.create_standalone(None, None).await.unwrap();
        assert!(node.client.is_none());
        assert!(node.path.join("node.key").is_file());
        let lease = HostLease::acquire(&node.path).unwrap();
        let client = NativeClient::open(lease.directory(), Ipv4Addr::UNSPECIFIED)
            .await
            .unwrap();
        client.close().await.unwrap();
        drop(lease);
        std::fs::remove_dir_all(base).unwrap();
    }
    use miocube_native::{service_policy::ServiceRule, windows_service::user_bridge::VerifyingKey};
    use miocube_types::clipboard::ClipboardCapability;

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
        let mut controller = FileController::new(tokio::sync::mpsc::unbounded_channel().0);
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
                .perform(
                    &host_control,
                    shares::Action::Access("peer".into(), allowed),
                )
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
        let files =
            FileController::new(tokio::sync::mpsc::unbounded_channel().0).snapshot(dto.into());
        assert_eq!(files.allowed_peers, vec!["peer".to_owned()]);
    }

    #[test]
    fn service_share_retains_selection_until_host_accepts_it() {
        use miocube_types::host_ipc::{
            HostControl, HostControlCall, UserControlRequest, UserControlResponse,
        };

        struct Host {
            attempts: Mutex<std::collections::VecDeque<usize>>,
            paths: Vec<PathBuf>,
        }

        impl HostControl for Host {
            fn call(&self, request: UserControlRequest) -> HostControlCall<'_> {
                let UserControlRequest::SubmitFileShare { peer, paths } = request else {
                    panic!("unexpected host request: {request:?}");
                };
                assert_eq!(peer, "peer");
                assert_eq!(paths, self.paths);
                let attempt = self.attempts.lock().unwrap().pop_front().unwrap();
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

        let dir =
            std::env::temp_dir().join(format!("miocube-service-share-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let host = Host {
            attempts: Mutex::new([1, 2, 3].into()),
            paths: (1..=5).map(|i| dir.join(format!("{i}.txt"))).collect(),
        };
        let target = NodeBackend::Service(&host);
        let mut controller = FileController::new(tokio::sync::mpsc::unbounded_channel().0);
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                controller
                    .perform(&target, shares::Action::Select(host.paths.clone()))
                    .await
                    .unwrap();
                let selected = controller.selected().unwrap().clone();
                assert_eq!(
                    selected.names,
                    ["1.txt", "2.txt", "3.txt", "4.txt", "5.txt"]
                );
                let (done, receiver) = std::sync::mpsc::channel();
                drop(receiver);
                assert!(
                    controller
                        .select_external(
                            Ok(NodeBackend::Service(&host)),
                            vec![dir.join("replacement.txt")],
                            done
                        )
                        .is_err()
                );
                assert!(controller.selected() == Some(&selected));

                // Selection must work before the files exist. The companion may
                // authorize them only now, when submitting to a specific peer.
                for path in &host.paths {
                    std::fs::write(path, b"file").unwrap();
                }
                async fn send(
                    controller: &mut FileController,
                    target: &NodeBackend<'_>,
                    action: shares::Action,
                ) -> Result<(), ClientError> {
                    controller.perform(target, action).await?;
                    #[cfg(windows)]
                    {
                        let (id, peer, _approval) = controller.prepared().await?;
                        controller.submit_prepared(target, id, peer).await?;
                    }
                    Ok(())
                }
                let submit = || shares::Action::Submit {
                    selection: selected.id,
                    peer: "peer".into(),
                };
                for expected in ["control pipe disconnected", "不能接收文件"] {
                    assert_eq!(
                        send(&mut controller, &target, submit())
                            .await
                            .unwrap_err()
                            .to_string(),
                        expected
                    );
                    assert!(controller.selected() == Some(&selected));
                }
                send(&mut controller, &target, submit()).await.unwrap();
                assert!(controller.selected().is_none());
                assert!(send(&mut controller, &target, submit()).await.is_err());
                assert!(host.attempts.lock().unwrap().is_empty());
            });
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn unopened_controller() -> Controller {
        Controller::new(
            PathBuf::new(),
            WorkerOptions::default(),
            Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(windows)]
            ActiveClient::default(),
            tokio::sync::mpsc::unbounded_channel().0,
        )
    }

    #[tokio::test]
    async fn standalone_guest_reads_the_note_from_the_issuing_node() -> Result<(), ClientError> {
        use miocube_native::{
            resources::ResourceConfig,
            service_policy::{GuestInvitation, now},
        };
        use std::fs;

        const NOTE: &str = "Visiting laptop";
        let base = std::env::temp_dir().join(format!("miocube-guest-{}", std::process::id()));
        fs::create_dir(&base)?;
        let path = base.join("node");
        let client = NativeClient::create_with_resources(
            &path,
            Ipv4Addr::LOCALHOST,
            ResourceConfig {
                replacement: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await?;
        client.export_recovery_card(Some("test passphrase")).await?;
        client.acknowledge_recovery_saved().await?;
        client
            .set_service_rule(
                client.status().await.node.node_id,
                Service::Files,
                None,
                ServiceRule {
                    guests: true,
                    ..Default::default()
                },
            )
            .await?;

        // Qualify the Android shell fixture in the actual note directory.
        #[cfg(target_os = "android")]
        {
            let source = path.join("link-probe");
            let target = path.join("rename-probe");
            fs::write(&source, b"probe")?;
            assert_eq!(
                fs::hard_link(&source, &target).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            fs::rename(source, &target)?;
            fs::remove_file(target)?;
        }

        let mut node = unopened_controller();
        // The controller leases a profile; it does not own the active
        // signing node's note directory (e.g. after network migration).
        node.path = base.join("host-profile");
        fs::create_dir(&node.path)?;
        node.attach_client(Arc::new(client));
        let create = Action::CreateGuest {
            alias: Some(NOTE.into()),
            service: AclService::Files,
            ttl_secs: 300,
        };
        let before = now();
        node.perform_action(create).await?;
        let receipt = node.state.lock().unwrap().one_shot_secret.clone().unwrap();
        assert_eq!(receipt.kind, OneShotSecretKind::Guest);
        let link = receipt.take().unwrap();
        let invitation = GuestInvitation::decode(link.as_str().as_bytes())?;
        let details = invitation.details()?;
        assert_eq!(invitation.id().to_string(), receipt.id.to_string());
        assert_eq!(details.service, Service::Files);
        assert!((before + 300..=now() + 300).contains(&details.expires));
        assert!(!String::from_utf8(invitation.encode()?)?.contains(NOTE));
        assert!(
            !invitation
                .record
                .windows(NOTE.len())
                .any(|w| w == NOTE.as_bytes())
        );

        let note_name = format!("guest-alias-{}.txt", invitation.id());
        assert_eq!(fs::read_to_string(path.join(&note_name))?, NOTE);
        assert!(!node.path.join(&note_name).exists());
        node.retire_waiters().cancel_and_join().await;
        Arc::into_inner(node.take_standalone_client().unwrap())
            .expect("sole client owner")
            .close()
            .await?;

        let reopened = NativeClient::open(&path, Ipv4Addr::LOCALHOST).await?;
        let guests = host_features::read_host_features(&reopened, false, false)
            .await
            .guests
            .unwrap();
        assert_eq!(guests.len(), 1);
        let saved = guests.iter().find(|row| row.id == receipt.id).unwrap();
        assert!(!saved.ended);
        assert_eq!(saved.alias.as_deref(), Some(NOTE));
        assert_eq!(saved.expires_at_unix_ms, details.expires * 1000);
        reopened.close().await?;
        fs::remove_dir_all(base)?;
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn recovery_verification_needs_neither_a_node_nor_a_companion_pipe() {
        use miocube_native::{
            recovery_card::PlaintextPaperConfirmation,
            resources::ResourceConfig,
            windows_service::{
                AgentBridgeHub,
                config::ServiceConfig,
                leases::LeaseRegistry,
                user_bridge::{ServiceLinkLog, UserBridgeHub},
            },
        };

        async fn verify(
            node: &mut Controller,
            source: RecoveryCardSource,
            password: Option<&str>,
        ) -> VerifyRecoveryOutcome {
            node.perform(Action::VerifyRecoveryCard {
                source,
                passphrase: password.map(|p| p.to_owned().into()),
            })
            .await
            .unwrap();
            assert!(node.state.lock().unwrap().recovery_verification_running);
            let result = node.features.wait().await;
            node.finish_feature(result);
            let state = node.state.lock().unwrap();
            assert!(!state.recovery_verification_running);
            state.recovery_verification.clone().unwrap()
        }

        let base = std::env::temp_dir().join(format!("miocube-verify-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        let client = NativeClient::create_with_resources(
            base.join("node"),
            Ipv4Addr::LOCALHOST,
            ResourceConfig {
                replacement: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let network = miocube_types::NetworkId::from(client.status().await.node.anchor);
        let paper = client
            .render_recovery_paper(PlaintextPaperConfirmation::Confirmed)
            .await
            .unwrap();
        let password = "offline card passphrase";
        let encrypted = base.join("encrypted.card");
        std::fs::write(
            &encrypted,
            client.render_recovery_card(Some(password)).await.unwrap(),
        )
        .unwrap();
        let oversized = base.join("oversized.card");
        std::fs::write(&oversized, vec![b' '; 16 * 1024 + 1]).unwrap();

        let hub = UserBridgeHub::with_service_node_host(
            ServiceConfig::new(Some("MioCubeVerifyTest".into()), Some(base.clone())).unwrap(),
            AgentBridgeHub::new(Arc::new(NoopSas)),
            LeaseRegistry::new(),
            ServiceLinkLog::Inactive,
            StopToken::new(),
        );
        let host = hub.service_node_host().unwrap();
        host.set_external_client(Some(Arc::new(client))).await;
        let mut node = unopened_controller();
        for companion in [false, true] {
            if companion {
                let (control, conn) = hub
                    .connect_control_duplex(5104, 1, StopToken::new())
                    .await
                    .unwrap();
                node.attach_control(Arc::new(control));
                node.mark_service_disconnected("control pipe disconnected");
                conn.await.unwrap().unwrap();
            }
            assert_eq!(node.is_service_attached(), companion);
            assert!(node.service_control().is_none());
            assert!(node.client.is_none());

            let pasted = RecoveryCardSource::Pasted(paper.to_string().into());
            let file = || RecoveryCardSource::File(encrypted.clone());
            for outcome in [
                verify(&mut node, pasted, None).await,
                verify(&mut node, file(), Some(password)).await,
            ] {
                assert!(outcome.ok);
                assert_eq!(outcome.network_id, Some(network));
            }
            let bad = verify(&mut node, file(), Some("wrong passphrase")).await;
            assert!(!bad.ok);
            assert_eq!(bad.network_id, None);
            assert_eq!(bad.message, "invalid recovery card or passphrase");
            for source in [
                RecoveryCardSource::File(oversized.clone()),
                RecoveryCardSource::Pasted(format!("{:<16385}", paper.as_str()).into()),
            ] {
                let bad = verify(&mut node, source, None).await;
                assert!(!bad.ok);
                assert_eq!(bad.network_id, None);
                assert_eq!(bad.message, "recovery card input is too large");
            }
        }

        // A completion queued before reattachment must not enter the new session.
        node.perform(Action::VerifyRecoveryCard {
            source: RecoveryCardSource::Pasted(paper.to_string().into()),
            passphrase: None,
        })
        .await
        .unwrap();
        let stale = node.features.wait().await;
        let (control, conn) = hub
            .connect_control_duplex(5104, 1, StopToken::new())
            .await
            .unwrap();
        node.attach_control(Arc::new(control));
        node.finish_feature(stale);
        assert!(node.state.lock().unwrap().recovery_verification.is_none());
        let response = node
            .service_control()
            .unwrap()
            .call(UserControlRequest::GetUiSnapshot)
            .await
            .unwrap();
        let UserControlResponse::UiSnapshot { snapshot } = response else {
            panic!("expected reconnected host snapshot")
        };
        assert_eq!(snapshot.network_anchor, Some(network));
        assert!(snapshot.holds_genesis);
        assert_eq!(snapshot.stage, ServiceNodeStage::RecoveryRequired);
        let status = host.active_client().unwrap().status().await;
        assert_eq!(status.recovery_exported, Some(false));
        assert!(!status.recovery_saved);
        node.mark_service_disconnected("test finished");
        conn.await.unwrap().unwrap();
        host.shutdown().await;
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn completed_before_replacement_cannot_publish_after_it() {
        let mut node = unopened_controller();
        // An unopened node returns an immediate backup error. Hold that
        // completion past retirement so aborting the waiter alone cannot help.
        let backup = || Action::ExportEncryptedBackup {
            path: PathBuf::new(),
            passphrase: String::from("test passphrase").into(),
        };
        node.perform_action(backup()).await.unwrap();
        let stale = node.features.wait().await;
        node.advance_epoch();
        node.perform_action(backup()).await.unwrap();
        node.finish_feature(stale);
        assert_eq!(
            node.state.lock().unwrap().backup_export,
            BackupExportState::Saving
        );
        assert!(node.features.secret.is_some());
        let current = node.features.wait().await;
        node.finish_feature(current);
        assert!(matches!(
            node.state.lock().unwrap().backup_export,
            BackupExportState::Failed(_)
        ));
    }

    #[tokio::test]
    async fn pending_service_snapshot_does_not_delay_worker_quit() {
        let mut node = unopened_controller();
        let (reply, response) = tokio::sync::oneshot::channel::<SnapshotResponse>();
        node.poll.request = Some(Box::pin(async move { response.await.unwrap() }));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut driver = crate::node::Driver::<JobResult>::new(receiver);
        let (done, closed) = tokio::sync::oneshot::channel();
        sender
            .send(crate::node::Submission {
                scope: node.commands.epoch(),
                action: Action::Quit(done),
            })
            .unwrap();
        tokio::select! {
            biased;
            _ = node.poll.wait() => panic!("snapshot should still be pending"),
            event = driver.next(&mut node.commands) => {
                use crate::node::{Dispatch, Event};
                let Event::Dispatch(Dispatch::Shutdown(Action::Quit(done))) = event else {
                    panic!("expected shutdown");
                };
                let result = node.quit().await.map_err(|error| error.to_string());
                assert!(driver.finish_shutdown(&mut node.commands, done, result));
            }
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
    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn standalone_recovery_export_encrypts_before_recording_export() {
        use miocube_native::recovery_card::RecoveryCard;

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
        node.set_client(client).await;
        let path = base.join("card.txt");
        async fn prepare(
            node: &mut Controller,
            passphrase: &str,
        ) -> Result<super::super::PreparedRecoveryFile, String> {
            let (receipt, result) = tokio::sync::oneshot::channel();
            node.perform(Action::PrepareRecoveryFile {
                passphrase: passphrase.to_owned().into(),
                receipt,
            })
            .await
            .unwrap();
            result.await.unwrap()
        }

        let empty = prepare(&mut node, "").await.err().unwrap();
        assert_eq!(empty, super::super::RECOVERY_PASSPHRASE_REQUIRED);
        let passphrase = "standalone card test passphrase";
        // Dismissing the desktop picker drops the prepared file without delivery.
        drop(prepare(&mut node, passphrase).await.unwrap());
        assert!(!path.exists());
        assert_eq!(
            node.client().unwrap().status().await.recovery_exported,
            Some(false)
        );

        let stale = prepare(&mut node, passphrase).await.unwrap();
        node.standalone_down().await.unwrap();
        node.open_saved_standalone().await.unwrap();
        let (receipt, result) = tokio::sync::oneshot::channel();
        node.perform(Action::SaveRecoveryFile {
            file: stale,
            destination: base.join("original-node-card.txt"),
            receipt,
        })
        .await
        .unwrap();
        assert!(result.await.unwrap().is_err());
        assert_eq!(
            node.client().unwrap().status().await.recovery_exported,
            Some(false)
        );

        let file = prepare(&mut node, passphrase).await.unwrap();
        let (receipt, closed_form) = tokio::sync::oneshot::channel();
        drop(closed_form);
        node.perform(Action::SaveRecoveryFile {
            file,
            destination: path.clone(),
            receipt,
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

        assert!(!node.client().unwrap().status().await.recovery_saved);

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
        let native = clipboard_snapshot(status.clone(), Some(policy), &devices).unwrap();
        let allowed = virtual_network_key(&devices[0].id).unwrap();
        let service =
            clipboard_from_service(&ServiceClipboardSnapshot::new(status, [allowed]), &devices)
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
}

// Service mode has a separately authenticated Conn #3. A standalone window
// has no companion: attach an in-app receiver only on the unlocked console.
#[cfg(windows)]
fn unlocked_console() -> bool {
    use windows::{Win32::System::RemoteDesktop::*, core::PWSTR};

    // SAFETY: WTS owns the returned buffer. Check the level and size before
    // reading the union and free it exactly once, including on mismatch.
    unsafe {
        let mut session = 0;
        if ProcessIdToSessionId(std::process::id(), &mut session).is_err()
            || session != WTSGetActiveConsoleSessionId()
        {
            return false;
        }
        let mut data = PWSTR::null();
        let mut len = 0;
        if WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut data, &mut len)
            .is_err()
            || data.is_null()
        {
            return false;
        }
        let unlocked = len as usize >= size_of::<WTSINFOEXW>() && {
            let info = &*data.0.cast::<WTSINFOEXW>();
            let state = &info.Data.WTSInfoExLevel1;
            info.Level == 1
                && state.SessionId == session
                && state.SessionState == WTSActive
                && state.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
        };
        WTSFreeMemory(data.0.cast());
        unlocked
    }
}

#[cfg(windows)]
fn service_notification_feed(
    snapshot: miocube_types::notifications::NotificationDrawerSnapshot,
) -> crate::notifications_v3::Feed {
    use miocube_types::notifications::{
        NotificationDrawerEvent as Event, NotificationHostCommand as Command,
    };
    let user_session = snapshot.user_session;
    let commands = snapshot
        .events
        .into_iter()
        .map(|event| match event {
            Event::ClearScope {
                origin_device_id,
                epoch,
            } => Command::ClearScope {
                user_session,
                origin_device_id,
                epoch,
            },
            Event::Pending {
                origin_device_id,
                epoch,
                item_id,
                revision,
                request_id,
            } => Command::Pending {
                user_session,
                origin_device_id,
                epoch,
                item_id,
                revision,
                request_id,
            },
            Event::Result {
                origin_device_id,
                epoch,
                request_id,
                outcome,
            } => Command::Result {
                user_session,
                origin_device_id,
                epoch,
                request_id,
                outcome,
            },
            Event::Navigate { target } => Command::Navigate {
                user_session,
                target,
            },
        })
        .collect();
    crate::notifications_v3::Feed {
        session: user_session,
        commands,
        items: Some(snapshot.items),
    }
}

#[cfg(windows)]
impl Worker {
    pub(crate) fn notification_feed(&self, service: bool) -> Option<crate::notifications_v3::Feed> {
        use crate::notifications_v3::Feed;
        use miocube_native::{native_notifications::Suspension, windows_notifications};
        use miocube_types::notifications::NotificationCapabilityState::*;

        let mut active = self.active_client.lock().unwrap();
        if service {
            if active.control.as_ref()?.is_closed() {
                return None;
            }
            let session = windows_notifications::drawer_session()?;
            return Some(service_notification_feed(
                windows_notifications::drain_drawer(session)?,
            ));
        }
        let client = active.client.upgrade()?;
        let native = client.notifications();
        if !unlocked_console() {
            if let Some(old) = active.notifications.take() {
                native.detach_bridge(old.user_session, Suspension::Locked);
            }
            return None;
        }
        if active
            .notifications
            .as_ref()
            .is_none_or(|h| h.events.is_closed())
        {
            native.set_capabilities(Unsupported, Ready, Unsupported);
            active.notifications = Some(native.attach_bridge());
        }
        let handle = active.notifications.as_mut()?;
        let mut commands = Vec::new();
        while let Ok(command) = handle.commands.try_recv() {
            commands.push(command);
        }
        (!handle.commands.is_closed()).then_some(Feed {
            session: handle.user_session,
            commands,
            items: None,
        })
    }

    pub(crate) fn submit_notification(
        &self,
        service: bool,
        event: miocube_types::notifications::NotificationHostEvent,
    ) -> bool {
        let active = self.active_client.lock().unwrap();
        if service {
            return active.control.as_ref().is_some_and(|control| {
                !control.is_closed() && miocube_native::windows_notifications::submit(event)
            });
        }
        unlocked_console()
            && active.notifications.as_ref().is_some_and(|h| {
                h.user_session == crate::notifications_v3::event_session(&event)
                    && h.events.try_send(event).is_ok()
            })
    }
}

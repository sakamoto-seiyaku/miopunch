use crate::diagnostics::DiagnosticError;
#[cfg(all(feature = "host-runtime", any(not(target_os = "android"), test)))]
use miocube_native::windows_service::user_bridge::UserControlClient;
#[cfg(feature = "host-runtime")]
pub use miocube_native::windows_service::user_protocol::DeviceConfirmation;
#[cfg(all(feature = "host-runtime", any(windows, target_os = "android", test)))]
use miocube_native::{management_auth::NetworkAnchor, native_client::EndpointId};
use miocube_types::host_ipc::LocalApiAccessTier;
pub use miocube_types::host_ipc::{
    AclService, AclServiceSummary, ForwardProtocol, ForwardRuleSummary, GuestSummary,
    HostFeaturesSnapshot, LocalAclSnapshot, NetcheckReport, PrecodeState, PrecodeSummary,
    RemoteAclServiceSummary, RemoteAclSnapshot, RemotePolicyTarget, ServeRuleProtocol,
    ServeRuleSummary, TerminalEnvironmentsDto, TerminalProviderConfigDto, VerifyRecoveryOutcome,
    WebProxySessionDto,
};
pub use miocube_types::network_policy::{
    CustomNodeCapability, CustomNodeProbeResult, CustomNodeSpec, DailyServiceSubprefsDto,
    DataRelayRule, LocalNetworkPrefs, NetworkAccessPolicy, NetworkPolicySnapshotDto,
    NetworkPolicyValidationError, OFFICIAL_CLOUDFLARE_STUN_URL, OFFICIAL_HTTPS_OBSERVER_URL,
    OFFICIAL_IRC_SIGNALING_URL, OFFICIAL_IROH_RELAY_URL, OFFICIAL_MQTT_SIGNALING_URL,
    ObservationRule, ObservationTransportKind, RedactedCustomNodeDto, RelayAuthProbeOutcome,
    SignalingRule, SignalingTransportKind, split_url_and_token,
};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
use miocube_types::links::LinkThroughputMode;
use miocube_types::virtual_network::{
    SubnetAcceptMode, VirtualNetworkAclSnapshotDto, VirtualNetworkRuleEffect,
    VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
};
use miocube_types::{
    DigestId, IdParseError, NodeId, VerifyingKeyId, device::DeviceAction, host_ipc::LocalApiSecret,
};
#[cfg(not(feature = "host-runtime"))]
use miocube_types::{NetworkId as NetworkAnchor, NodeId as EndpointId};
use std::{future::poll_fn, pin::Pin, task::Poll};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::mpsc::UnboundedReceiver;
#[cfg(not(feature = "host-runtime"))]
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::{mpsc::UnboundedSender, oneshot};
#[cfg(feature = "host-runtime")]
pub(crate) mod backend;
mod command_loop;
pub(crate) use command_loop::NodeEpoch;
use command_loop::{Class, Command, CommandLoop, Dispatch, Ticket};
#[cfg(feature = "host-runtime")]
mod runtime;
#[cfg(all(feature = "host-runtime", target_os = "linux"))]
pub(crate) use runtime::linux_feed;
#[cfg(all(target_arch = "wasm32", feature = "web-host"))]
pub(super) mod web_backend;
#[cfg(all(test, feature = "host-runtime"))]
pub(crate) use backend::stage_from_status;
#[cfg(all(target_os = "linux", feature = "host-runtime"))]
pub mod linux_companion;
#[cfg(all(target_os = "linux", feature = "linux-gui"))]
pub use linux::worker;
#[cfg(all(
    feature = "host-runtime",
    not(all(target_os = "linux", feature = "linux-gui"))
))]
pub use runtime::worker;
#[cfg(all(target_arch = "wasm32", feature = "web-host"))]
pub use web_backend::worker;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalPeerWorkspaces {
    pub loading: bool,
    pub workspaces: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Device {
    pub id: String,
    pub display_name: Option<String>,
    pub own: bool,
    pub administrator: bool,
}

pub(super) fn virtual_network_key(id: &str) -> Result<VerifyingKeyId, IdParseError> {
    id.trim().parse().or_else(|_| {
        id.trim()
            .parse::<NodeId>()
            .map(|id| VerifyingKeyId::from_bytes(*id.as_bytes()))
    })
}

#[derive(Clone, PartialEq)]
pub struct PendingRequest {
    pub applicant: String,
    pub id: String,
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum RuntimeMode {
    #[default]
    Standalone,
    ServiceAttached {
        service_name: String,
        pipe_connected: bool,
        agent_active: bool,
        agent_session_id: Option<u32>,
    },
}

impl RuntimeMode {
    #[cfg(windows)]
    pub(crate) fn background_service_controls(&self) -> bool {
        self.is_service_attached()
    }

    pub fn is_service_attached(&self) -> bool {
        matches!(self, Self::ServiceAttached { .. })
    }

    pub fn badge_label(&self) -> &'static str {
        match self {
            Self::Standalone => "独立模式",
            Self::ServiceAttached { .. } => "服务模式",
        }
    }

    pub fn service_name(&self) -> Option<&str> {
        match self {
            Self::Standalone => None,
            Self::ServiceAttached { service_name, .. } => Some(service_name.as_str()),
        }
    }

    pub fn summary_line(&self) -> String {
        #[cfg(all(target_os = "linux", feature = "host-runtime"))]
        if let Self::ServiceAttached {
            service_name,
            pipe_connected,
            ..
        } = self
            && service_name == "miocube (UDS)"
        {
            return if *pipe_connected {
                "运行模式：Linux 伴随模式，已连接本机 miocube 守护进程"
            } else {
                "运行模式：Linux 伴随模式，正在等待原守护进程"
            }
            .into();
        }
        match self {
            Self::Standalone => "运行模式：独立模式".into(),
            Self::ServiceAttached {
                service_name,
                pipe_connected: true,
                agent_active: true,
                ..
            } => format!("运行模式：服务模式（{service_name}，已连接，桌面代理在线）"),
            Self::ServiceAttached {
                service_name,
                pipe_connected: true,
                agent_active: false,
                ..
            } => format!("运行模式：服务模式（{service_name}，已连接，桌面代理离线）"),
            Self::ServiceAttached {
                service_name,
                pipe_connected: false,
                ..
            } => format!("运行模式：服务模式（{service_name}，控制连接中断，正在重试）"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerOptions {
    pub standalone_only: bool,
    pub service_name: String,
    pub service_pipe_name: String,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        let service_name = miocube_types::host_ipc::DEFAULT_SERVICE_NAME.to_owned();
        let service_pipe_name = format!(r"\\.\pipe\MioCube.User.{service_name}");
        Self {
            standalone_only: false,
            service_name,
            service_pipe_name,
        }
    }
}

#[cfg(feature = "host-runtime")]
impl WorkerOptions {
    pub fn from_service_config(
        config: &miocube_native::windows_service::config::ServiceConfig,
        standalone_only: bool,
    ) -> Self {
        Self {
            standalone_only,
            service_name: config.service_name.clone(),
            service_pipe_name: config.user_pipe_name(),
        }
    }
}

static WORKER_OPTIONS: OnceLock<WorkerOptions> = OnceLock::new();

pub fn configure_worker_options(options: WorkerOptions) {
    let _ = WORKER_OPTIONS.set(options);
}

#[cfg(feature = "host-runtime")]
fn configured_worker_options() -> WorkerOptions {
    WORKER_OPTIONS.get().cloned().unwrap_or_default()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum NetcheckState {
    #[default]
    Idle,
    Running,
    Ready(NetcheckReport),
    Failed(String),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum CustomNodeProbeUiState {
    #[default]
    Idle,
    Probing {
        url: String,
    },
    Ready(CustomNodeProbeResult),
    Failed(String),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum BackupExportState {
    #[default]
    Idle,
    Saving,
    Saved,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OneShotSecretKind {
    Precode,
    Guest,
}

#[derive(Clone)]
pub struct OneShotSecret {
    pub kind: OneShotSecretKind,
    pub id: DigestId,
    value: Arc<Mutex<Option<LocalApiSecret>>>,
}

impl OneShotSecret {
    #[cfg(any(feature = "host-runtime", test))]
    pub(crate) fn new(kind: OneShotSecretKind, id: DigestId, value: LocalApiSecret) -> Self {
        Self {
            kind,
            id,
            value: Arc::new(Mutex::new(Some(value))),
        }
    }

    /// Take the invitation once across all cloned snapshots. The returned
    /// value wipes on drop; keep it only for the lifetime of the receipt UI.
    pub fn take(&self) -> Option<LocalApiSecret> {
        self.value.lock().expect("one-shot invitation").take()
    }
}

impl PartialEq for OneShotSecret {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.value, &other.value)
    }
}

#[cfg(any(test, all(target_os = "android", feature = "host-runtime")))]
use crate::android_bridge::AndroidHostSnapshot;
#[cfg(any(target_os = "android", test))]
pub(crate) use crate::android_bridge::AndroidHostState;
#[cfg(any(target_os = "android", test))]
pub(crate) use crate::android_bridge::downloads::{DownloadExportStage, DownloadExportState};

// lib.rs only mounts the Android bridge on Android and in tests. Type-check
// the same worker in desktop library builds, without linking JNI.
#[cfg(not(any(target_os = "android", test)))]
#[path = "android_bridge/downloads.rs"]
#[allow(dead_code)]
mod downloads;

// A slow preference read must neither block lease observation nor overwrite
// a setting the user has since changed.
#[cfg(any(test, all(target_os = "android", feature = "host-runtime")))]
pub(crate) async fn read_android_boot(
    state: Arc<Mutex<Snapshot>>,
    read: impl Future<Output = Result<bool, String>>,
) {
    let boot = read.await;
    let mut state = state.lock().expect("onboarding view state");
    state.auto_start_on_boot.get_or_insert(boot);
    drop(state);
    view_updates().send_replace(());
}

pub(crate) type ConflictDetail = (
    miocube_types::virtual_network::SubnetConflictQuery,
    Arc<miocube_types::virtual_network::SubnetConflictPage>,
);

#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    pub(crate) scope: NodeEpoch,
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    pub(crate) web: Arc<serde_json::Value>,
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    pub(crate) web_forward: Arc<serde_json::Value>,
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    pub(crate) web_tasks: Vec<Arc<serde_json::Value>>,
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    pub(crate) web_receiving: bool,
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    pub(crate) terminal_output: Arc<str>,
    #[cfg(any(target_os = "android", test))]
    pub(crate) virtual_network_runtime:
        Option<miocube_types::virtual_network::VirtualNetworkRuntimeDto>,
    #[cfg(any(target_os = "android", test))]
    pub(crate) android_host_state: AndroidHostState,
    #[cfg(any(target_os = "android", test))]
    pub(crate) android_host_attached: bool,
    #[cfg(any(target_os = "android", test))]
    pub(crate) android_host_generation: i64,
    #[cfg(any(target_os = "android", test))]
    pub(crate) android_has_identity: bool,
    #[cfg(any(target_os = "android", test))]
    pub(crate) auto_start_on_boot: Option<Result<bool, String>>,
    #[cfg(any(target_os = "android", test))]
    pub(crate) auto_start_write_error: Option<String>,
    #[cfg(any(target_os = "android", test))]
    pub(crate) downloads_export: std::collections::BTreeMap<String, DownloadExportState>,
    pub stage: Stage,
    pub removed_reason: RemovedReason,
    pub runtime_mode: RuntimeMode,
    pub(crate) service_access_tier: Option<LocalApiAccessTier>,
    pub network_paused: bool,
    pub guest_mode: bool,
    pub virtual_network: Option<VirtualNetworkStatusDto>,
    pub(crate) conflict_page: Option<ConflictDetail>,
    #[cfg(all(feature = "host-runtime", target_os = "android"))]
    pub wifi_selection: Option<miocube_native::native_client::WifiSelection>,
    pub(crate) provider_acl: ProviderAcl,
    pub virtual_network_stale: bool,
    pub netcheck: NetcheckState,
    pub host_features: Option<HostFeaturesSnapshot>,
    pub terminal_workspaces: std::collections::BTreeMap<String, TerminalPeerWorkspaces>,
    pub web_origins: Vec<String>,
    pub web_trust_roots_pem: Vec<String>,
    pub terminal_provider: Option<TerminalProviderConfigDto>,
    pub terminal_environments: Option<TerminalEnvironmentsDto>,
    pub last_web_proxy: Option<WebProxySessionDto>,
    pub last_created_terminal: Option<(u64, String, String)>,
    pub precodes: Option<Arc<Vec<PrecodeSummary>>>,
    pub device_operations: Option<Arc<serde_json::Value>>,
    pub exit_pending: bool,
    #[cfg(windows)]
    pub(crate) host_selected: bool,
    pub notifications: miocube_types::notifications::NotificationHostStatus,
    #[cfg(target_os = "android")]
    pub recovery_exported: bool,
    pub recovery_verification_running: bool,
    pub recovery_verification: Option<VerifyRecoveryOutcome>,
    pub backup_export: BackupExportState,
    pub one_shot_secret: Option<OneShotSecret>,
    pub devices: Vec<Device>,
    pub requests: Vec<PendingRequest>,
    pub display_name: Option<String>,
    pub has_device_alias: bool,
    pub administrator: bool,
    pub holds_genesis: bool,
    pub code: String,
    pub message: String,
    pub(crate) last_error: Option<DiagnosticError>,
    pub(crate) service_last_error: Option<DiagnosticError>,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    pub(crate) files: crate::shares::Snapshot,
    #[cfg(windows)]
    pub external_share: u64,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) desktop_input: crate::desktop_input::ViewState,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    pub(crate) desktop_stream: crate::desktop_stream::ViewState,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    pub(crate) links: crate::links::Snapshot,
    pub clipboard: Option<crate::clipboard::Panel>,
    pub custom_node_probe: CustomNodeProbeUiState,
    pub desktop_autostart_enabled: Option<bool>,
}

impl Snapshot {
    #[cfg(any(test, all(target_os = "android", feature = "host-runtime")))]
    pub(crate) fn apply_android_host<C>(
        &mut self,
        host: &AndroidHostSnapshot<C>,
        has_identity: bool,
        pairing: bool,
    ) {
        if self.android_host_attached && self.android_host_generation != host.generation {
            *self = Self {
                auto_start_on_boot: self.auto_start_on_boot.take(),
                auto_start_write_error: self.auto_start_write_error.take(),
                desktop_stream: self.desktop_stream.clone(),
                ..Self::default()
            };
        }
        self.android_host_generation = host.generation;
        self.android_host_state = host.phase.clone();
        self.android_has_identity = has_identity;
        self.android_host_attached = host.client.is_some();
        if pairing || self.android_host_attached {
            return;
        }
        self.network_paused = host.phase == AndroidHostState::Stopped && has_identity;
        self.stage = match host.phase {
            AndroidHostState::Starting => Stage::Starting,
            AndroidHostState::Stopped if !has_identity => Stage::New,
            AndroidHostState::Stopped
            | AndroidHostState::Stopping
            | AndroidHostState::Failed(_) => Stage::Down,
            AndroidHostState::Running => unreachable!("running lease without client"),
        };
    }

    pub(crate) fn desktop_exit_blocker(&self) -> Option<&'static str> {
        if self.exit_pending {
            return None;
        }
        if !self.runtime_mode.is_service_attached()
            || self.runtime_mode.service_name() == Some("miocube (UDS)")
        {
            return None;
        }
        match self.service_access_tier {
            Some(LocalApiAccessTier::Admin | LocalApiAccessTier::Operator) => None,
            Some(LocalApiAccessTier::ReadOnly) => {
                Some("暂停并退出桌面应用需要操作员（Operator）权限，请联系本机管理员委派。")
            }
            None => Some("等待后台服务确认退出权限。"),
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct ProviderAcl {
    // None selects this device, including before its first successful read.
    remote: Option<VerifyingKeyId>,
    rules: Option<VirtualNetworkAclSnapshotDto>,
    freshness: AclFreshness,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum AclFreshness {
    #[default]
    Pending,
    #[cfg(feature = "host-runtime")]
    Current,
    Stale,
}

impl ProviderAcl {
    #[cfg(feature = "host-runtime")]
    fn begin_read(&mut self, remote: Option<VerifyingKeyId>) {
        if self.remote != remote {
            self.rules = None;
        }
        self.remote = remote;
        self.freshness = AclFreshness::Pending;
    }
}

impl Snapshot {
    #[allow(dead_code)]
    pub(crate) fn effective_network_policy(&self) -> NetworkPolicySnapshotDto {
        self.host_features
            .as_ref()
            .and_then(|features| features.network_policy.clone())
            .unwrap_or_else(|| {
                NetworkPolicySnapshotDto::from_policy(
                    &NetworkAccessPolicy::default_official(),
                    self.holds_genesis,
                )
            })
    }

    #[allow(dead_code)]
    pub(crate) fn editable_network_policy(&self) -> NetworkAccessPolicy {
        let dto = self.effective_network_policy();
        NetworkAccessPolicy {
            revision: dto.revision,
            updated_at_ms: dto.updated_at_ms,
            custom_nodes: dto
                .custom_nodes
                .into_iter()
                .map(|node| CustomNodeSpec {
                    id: node.id,
                    url: node.url,
                    label: node.label,
                    auth_token: None,
                    capabilities: node.capabilities,
                })
                .collect(),
            data_relays: dto.data_relays,
            signaling: dto.signaling,
            observation: dto.observation,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn effective_local_network_prefs(&self) -> LocalNetworkPrefs {
        self.host_features
            .as_ref()
            .and_then(|features| features.local_network_prefs)
            .unwrap_or_default()
    }

    #[allow(dead_code)]
    pub(crate) fn effective_daily_subprefs(&self) -> DailyServiceSubprefsDto {
        self.host_features
            .as_ref()
            .and_then(|features| features.daily_subprefs)
            .unwrap_or_default()
    }

    #[allow(dead_code)]
    pub(crate) fn effective_desktop_autostart(&self) -> bool {
        self.desktop_autostart_enabled
            .or_else(|| {
                self.host_features
                    .as_ref()
                    .and_then(|features| features.daily_subprefs)
                    .and_then(|subprefs| subprefs.autostart_enabled)
            })
            .unwrap_or(false)
    }

    pub(crate) fn virtual_network_member(&self) -> Result<(), &'static str> {
        if self.guest_mode {
            return Err("访客模式不提供虚拟组网。");
        }
        if self.stage != Stage::Ready
            || self.network_paused
            || matches!(
                self.runtime_mode,
                RuntimeMode::ServiceAttached {
                    pipe_connected: false,
                    ..
                }
            )
        {
            return Err("请先上线并加入网络。");
        }
        if !self.devices.iter().any(|device| device.own) {
            return Err("当前设备不是网络成员。");
        }
        Ok(())
    }

    pub(crate) fn acl_view(&self) -> ProviderAclView<'_> {
        ProviderAclView(self)
    }
}

pub(crate) struct ProviderAclView<'a>(&'a Snapshot);

impl<'a> ProviderAclView<'a> {
    pub(crate) fn providers(&self) -> impl Iterator<Item = (VerifyingKeyId, &'a Device)> {
        let devices = if self.0.virtual_network_member().is_ok() {
            self.0.devices.as_slice()
        } else {
            &[]
        };
        devices
            .iter()
            .filter_map(|device| Some((virtual_network_key(&device.id).ok()?, device)))
    }

    fn resolve(&self, target: Option<VerifyingKeyId>) -> Option<VerifyingKeyId> {
        self.providers()
            .find(|(id, device)| target.map_or(device.own, |key| key == *id))
            .map(|(id, _)| id)
    }

    pub(crate) fn selected(&self) -> Option<VerifyingKeyId> {
        self.resolve(self.0.provider_acl.remote)
    }

    pub(crate) fn rules(&self) -> Option<&'a VirtualNetworkAclSnapshotDto> {
        let rules = self.0.provider_acl.rules.as_ref()?;
        (self.selected() == Some(rules.provider)).then_some(rules)
    }

    // Both the editor and queued commands consult the current state. A form
    // stays bound to its provider even if the selection changes before dispatch.
    pub(crate) fn can_save(&self, provider: Option<VerifyingKeyId>) -> Result<(), &'static str> {
        self.0.virtual_network_member()?;
        let cache = &self.0.provider_acl;
        let reload = "请先刷新当前提供者的访问规则再保存。";
        if self.0.virtual_network_stale || cache.freshness == AclFreshness::Stale {
            return Err(reload);
        }
        if cache.freshness == AclFreshness::Pending {
            return Err("正在读取当前提供者的访问规则。");
        }
        let rules = self.rules().ok_or(reload)?;
        if Some(rules.provider) != self.resolve(provider) {
            return Err(reload);
        }
        let status = self.0.virtual_network.as_ref().ok_or(reload)?;
        if cache.remote.is_some() && !status.can_edit_remote_acl {
            return Err("只读：没有修改其他设备访问规则的权限。");
        }
        if cache.remote.is_none() && !status.can_manage_local {
            return Err("只读：没有修改本机访问规则的权限。");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemovedReason {
    #[default]
    Unknown,
    SelfLeft,
    Kicked,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))] // Most stages are produced by the host.
pub enum Stage {
    #[default]
    Starting,
    Unavailable,
    Down,
    New,
    Recovery,
    RestoringAuthorization,
    Pairing,
    Contacting,
    AwaitingApproval,
    Saving,
    Rejected,
    Ready,
    Removed,
    GuestEnded,
}

#[cfg(feature = "host-runtime")]
pub(crate) const RECOVERY_PASSPHRASE_REQUIRED: &str = "请输入口令以加密恢复卡。";

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))]
pub enum RecoveryCardSource {
    File(PathBuf),
    Pasted(LocalApiSecret),
}

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))]
pub struct PreparedRecoveryFile {
    pub ciphertext: String,
    #[cfg(all(target_os = "android", feature = "host-runtime"))]
    pub(crate) android_client: std::sync::Weak<miocube_native::native_client::NativeClient>,
    #[cfg(feature = "host-runtime")]
    pub origin: RecoveryFileOrigin,
}

#[cfg(feature = "host-runtime")]
pub enum RecoveryFileOrigin {
    #[cfg(all(target_os = "linux", feature = "linux-gui"))]
    Uds(linux_companion::RecoveryOrigin),
    Standalone(miocube_native::native_client::RecoveryExportOrigin),
    #[cfg(any(not(target_os = "android"), test))]
    Service {
        connection: std::sync::Weak<UserControlClient>,
        run_id: miocube_types::host_ipc::NodeRunId,
        origin: miocube_types::host_ipc::RecoveryExportOrigin,
        node: String,
        network: miocube_types::NetworkId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitialSubnetRuleSpec {
    pub peers: Vec<VerifyingKeyId>,
    pub sub_prefix: Option<String>,
    pub selector: VirtualNetworkSelectorDto,
    pub effect: VirtualNetworkRuleEffect,
}

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))]
pub enum Action {
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    Web(&'static str, serde_json::Value),
    PauseNetwork,
    ResumeNetwork,
    #[cfg(target_os = "android")]
    SetAutoStartOnBoot(bool),
    RunNetcheck,
    RefreshVirtualNetwork,
    SubnetConflicts(miocube_types::virtual_network::SubnetConflictQuery),
    SetVirtualNetworkEnabled(bool),
    SetVirtualNetworkPool {
        ipv4_cidr: String,
        ipv6_ula: Option<String>,
    },
    ClaimVirtualIpConflict {
        ipv4: Option<String>,
        ipv6: Option<String>,
    },
    AdvertiseSubnetRoute {
        #[cfg(all(feature = "host-runtime", target_os = "android"))]
        selection: Option<miocube_native::native_client::WifiSelection>,
        cidr: String,
        route_id: Option<String>,
        label: Option<String>,
        backup_for: Option<String>,
        auto_approve: bool,
        initial_rules: Vec<InitialSubnetRuleSpec>,
    },
    #[cfg(all(feature = "host-runtime", target_os = "android"))]
    ReconfirmSubnetRoute {
        selection: Option<miocube_native::native_client::WifiSelection>,
        offer_id: DigestId,
    },
    WithdrawSubnetRoute {
        offer_id: DigestId,
    },
    ApproveSubnetRoute {
        offer_id: DigestId,
        provider: Option<VerifyingKeyId>,
        route_id: Option<String>,
        priority: Option<u16>,
        initial_rules: Vec<InitialSubnetRuleSpec>,
    },
    RevokeSubnetRoute {
        offer_id: DigestId,
    },
    AcceptSubnetRoute {
        route_id: String,
        mode: SubnetAcceptMode,
        preferred_provider: Option<String>,
    },
    UnacceptSubnetRoute {
        route_id: String,
    },
    RefreshVirtualNetworkAcl {
        provider: Option<VerifyingKeyId>,
    },
    SetVirtualIpRule {
        provider: Option<VerifyingKeyId>,
        peers: Vec<VerifyingKeyId>,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    SetSubnetRule {
        provider: Option<VerifyingKeyId>,
        route_id: String,
        peers: Vec<VerifyingKeyId>,
        sub_prefix: Option<String>,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    SetLocalServiceEnabled {
        service: AclService,
        enabled: bool,
    },
    SetLocalServicePeerRule {
        service: AclService,
        peer: NodeId,
        allowed: bool,
    },
    QueryRemoteProviderPolicies,
    SetRemoteProviderPolicy {
        provider: NodeId,
        service: AclService,
        target: RemotePolicyTarget,
        allowed: bool,
        expected_revision: Option<DigestId>,
    },
    AddServeRule {
        target: String,
        label: Option<String>,
        allowed_peers: Vec<NodeId>,
    },
    SetServeRuleEnabled {
        id: String,
        enabled: bool,
    },
    RemoveServeRule {
        id: String,
    },
    StartForward {
        peer: NodeId,
        bind_addr: String,
        target: String,
        protocol: ForwardProtocol,
    },
    StopForward {
        id: String,
    },
    ListTerminalWorkspaces {
        peer: String,
    },
    EndTerminalWorkspace {
        peer: String,
        workspace: String,
    },
    CreateTerminalWorkspace {
        peer: String,
        workspace: Option<String>,
    },
    LoadTerminalEnvironments,
    ConfigureTerminalProvider {
        directory: String,
        distribution: Option<String>,
        enabled: bool,
    },
    ConfigureWebOrigins {
        origins: Vec<String>,
        trust_roots_pem: Vec<String>,
    },
    OpenWebProxy {
        peer: String,
        url: String,
    },
    CloseWebProxy {
        id: String,
    },
    VerifyRecoveryCard {
        source: RecoveryCardSource,
        /// None explicitly selects paper-card verification.
        passphrase: Option<LocalApiSecret>,
    },
    ExportEncryptedBackup {
        path: PathBuf,
        passphrase: LocalApiSecret,
    },
    CreatePrecode {
        note: Option<String>,
        ttl_secs: u64,
        max_uses: u32,
    },
    RevokePrecode {
        id: DigestId,
    },
    CreateGuest {
        alias: Option<String>,
        service: AclService,
        ttl_secs: u64,
    },
    RevokeGuest {
        id: DigestId,
    },
    ClearOneShotSecret,
    Create(String),
    CreateTeamWithPolicy {
        display_name: Option<String>,
        policy: Option<NetworkAccessPolicy>,
    },
    SaveNetworkPolicy {
        policy: NetworkAccessPolicy,
        confirmation: Option<String>,
    },
    ResetNetworkPolicyOfficial,
    ProbeCustomNode {
        url: String,
        auth_token: Option<String>,
    },
    ClearCustomNodeProbe,
    SaveLocalNetworkPrefs(LocalNetworkPrefs),
    SetDailySubprefs(DailyServiceSubprefsDto),
    SetDesktopAutostart(bool),
    ReprobeMemberDirect {
        peer_id: String,
    },
    PrepareRecoveryFile {
        passphrase: LocalApiSecret,
        receipt: oneshot::Sender<Result<PreparedRecoveryFile, String>>,
    },
    #[cfg(any(not(target_os = "android"), test))]
    SaveRecoveryFile {
        file: PreparedRecoveryFile,
        destination: PathBuf,
        receipt: oneshot::Sender<Result<(), String>>,
    },
    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    ExportDiagnosticLog {
        path: PathBuf,
        receipt: oneshot::Sender<Result<(), String>>,
    },
    RecoverySaved,
    Join {
        invitation: LocalApiSecret,
        alias: String,
        precode: bool,
    },
    Pair(String),
    CancelPair,
    CancelJoin,
    Invite,
    Deliver(String),
    Decide(String, String, bool),
    Manage(String, DeviceAction),
    #[cfg(feature = "host-runtime")]
    DeviceConfirmation(DeviceConfirmation),
    SaveAlias(String),
    UseSystemName,
    Retry,
    ClipboardEnabled(bool),
    ClipboardAccess(String, bool),
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    Files(crate::shares::Action),
    #[cfg(all(windows, feature = "host-runtime"))]
    ExternalShare(
        crate::windows_share::IncomingSelection,
        miocube_share_ipc::ShareHost,
        std::sync::mpsc::Sender<Result<(), String>>,
    ),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    DesktopInput(crate::desktop_input::Action),
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    DesktopStream(crate::desktop_stream::Action),
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    StartPing(NetworkAnchor, EndpointId),
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    StopPing(NetworkAnchor, EndpointId),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    StartThroughput(NetworkAnchor, EndpointId, LinkThroughputMode),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    StopThroughput(NetworkAnchor, EndpointId),
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    MemberDataRelayEnabled(bool),
    #[cfg(windows)]
    ControlBackgroundService(bool),
    RestartBackgroundService,
    #[cfg(any(windows, test, feature = "linux-gui", not(feature = "host-runtime")))]
    Quit(oneshot::Sender<Result<(), String>>),
}

#[cfg(all(windows, feature = "host-runtime"))]
type ActiveClient = Arc<Mutex<backend::ActiveHandle>>;

pub(crate) struct Submission {
    pub(crate) scope: NodeEpoch,
    pub(crate) action: Action,
}

#[cfg(all(windows, feature = "host-runtime"))]
impl Snapshot {
    fn share_host(&self) -> Result<miocube_share_ipc::ShareHost, String> {
        use miocube_share_ipc::ShareHost;
        if !self.host_selected || self.exit_pending {
            return Err("尚无法确认当前分享宿主。".into());
        }
        match &self.runtime_mode {
            RuntimeMode::Standalone => Ok(ShareHost::Standalone),
            RuntimeMode::ServiceAttached {
                service_name,
                pipe_connected: true,
                ..
            } => Ok(ShareHost::Service(service_name.clone())),
            _ => Err("分享宿主已断开。".into()),
        }
    }
}

impl Worker {
    #[cfg(all(windows, feature = "host-runtime"))]
    pub(crate) fn share_host(&self) -> Result<miocube_share_ipc::ShareHost, String> {
        self.state
            .lock()
            .expect("onboarding view state")
            .share_host()
    }

    pub(crate) fn submit(&self, scope: NodeEpoch, action: Action) -> Result<(), ()> {
        self.sender
            .send(Submission { scope, action })
            .map_err(|error| {
                error.0.action.reject();
            })
    }

    #[cfg(any(windows, test, all(target_os = "linux", feature = "linux-gui")))]
    pub(crate) fn observed_scope(&self) -> NodeEpoch {
        self.state.lock().expect("onboarding view state").scope
    }
}

// One worker per process; each mounted root has its own cursor. Coalesce
// native command bursts and web projections before borrowing the shared view.
pub(super) fn view_updates() -> &'static tokio::sync::watch::Sender<()> {
    static UPDATES: OnceLock<tokio::sync::watch::Sender<()>> = OnceLock::new();
    UPDATES.get_or_init(|| tokio::sync::watch::channel(()).0)
}

// Presentation demand for the process-wide worker. Never gates service
// authority, delivery of commands, or the lifetime of a transfer.
#[cfg(feature = "host-runtime")]
pub(super) static VN_VISIBLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
pub(super) static TRAY_HIDDEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub struct Worker {
    pub(crate) sender: UnboundedSender<Submission>,
    pub state: Arc<Mutex<Snapshot>>,
    #[cfg(all(windows, feature = "host-runtime"))]
    pub(crate) active_client: ActiveClient,
}

#[derive(PartialEq, Eq)]
pub(super) enum ObjectKey {
    Remote(NodeId, AclService),
    Local(AclService),
    VirtualAcl(Option<VerifyingKeyId>),
    VirtualNetwork,
    Serve(String),
    NewServe,
    Forward(String),
    Bind(String),
    Terminal(String),
    WebProxy,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    MemberRelay,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    FileTask(String),
}

impl Command for Action {
    type Key = ObjectKey;

    fn reject(self) {
        let message = "节点或连接已变化，请刷新后重试。";
        match self {
            Self::PrepareRecoveryFile { receipt, .. } => {
                let _ = receipt.send(Err(message.into()));
            }
            #[cfg(any(not(target_os = "android"), test))]
            Self::SaveRecoveryFile { receipt, .. } => {
                let _ = receipt.send(Err(message.into()));
            }
            #[cfg(all(feature = "host-runtime", any(windows, test)))]
            Self::ExportDiagnosticLog { receipt, .. } => {
                let _ = receipt.send(Err(message.into()));
            }
            #[cfg(any(windows, test, feature = "linux-gui", not(feature = "host-runtime")))]
            Self::Quit(done) => {
                let _ = done.send(Err(message.into()));
            }
            #[cfg(all(windows, feature = "host-runtime"))]
            Self::ExternalShare(_, _, done) => {
                let _ = done.send(Err(message.into()));
            }
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Self::DesktopInput(crate::desktop_input::Action::Save { done, .. }) => {
                let _ = done.send(Err(message.into()));
            }
            #[cfg(all(
                any(windows, test, not(feature = "host-runtime")),
                any(not(target_os = "android"), test)
            ))]
            Self::Files(crate::shares::Action::SavedPath { reply, .. }) => {
                let _ = reply.send(Err(message.into()));
            }
            _ => {}
        }
    }

    fn class(&self) -> Class<ObjectKey> {
        use ObjectKey::*;
        Class::Object(match self {
            #[cfg(any(windows, test, feature = "linux-gui", not(feature = "host-runtime")))]
            Self::Quit(_) => return Class::Shutdown,
            Self::SetRemoteProviderPolicy {
                provider, service, ..
            } => Remote(*provider, *service),
            Self::QueryRemoteProviderPolicies | Self::RefreshVirtualNetwork => {
                return Class::Refresh;
            }
            Self::RunNetcheck
            | Self::ClearOneShotSecret
            | Self::ProbeCustomNode { .. }
            | Self::ClearCustomNodeProbe
            | Self::ReprobeMemberDirect { .. } => return Class::Immediate,
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Self::MemberDataRelayEnabled(_) => MemberRelay,
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Self::Files(
                crate::shares::Action::Cancel(task)
                | crate::shares::Action::Abandon(task)
                | crate::shares::Action::ClearPartial(task)
                | crate::shares::Action::CheckResult(task)
                | crate::shares::Action::Continue { task, .. }
                | crate::shares::Action::Decide { task, .. },
            ) => FileTask(task.clone()),
            Self::SetLocalServiceEnabled { service, .. }
            | Self::SetLocalServicePeerRule { service, .. } => Local(*service),
            Self::ClipboardEnabled(_) | Self::ClipboardAccess(..) => Local(AclService::Clipboard),
            #[cfg(all(
                any(windows, test, not(feature = "host-runtime")),
                not(target_os = "android")
            ))]
            Self::Files(
                crate::shares::Action::Receive(_)
                | crate::shares::Action::Access(..)
                | crate::shares::Action::SetReceiveFolder(_),
            ) => Local(AclService::Files),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Self::DesktopInput(
                crate::desktop_input::Action::Enable(_)
                | crate::desktop_input::Action::Permit { .. },
            ) => Local(AclService::DesktopInput),
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Self::DesktopStream(
                crate::desktop_stream::Action::HostEnabled(_)
                | crate::desktop_stream::Action::Access(..)
                | crate::desktop_stream::Action::DisconnectViewer,
            ) => Local(AclService::DesktopStream),
            Self::AddServeRule { .. } => NewServe,
            Self::SetServeRuleEnabled { id, .. } | Self::RemoveServeRule { id } => {
                Serve(id.clone())
            }
            Self::StartForward { bind_addr, .. } => Bind(bind_addr.clone()),
            Self::StopForward { id } => Forward(id.clone()),
            Self::ListTerminalWorkspaces { peer }
            | Self::EndTerminalWorkspace { peer, .. }
            | Self::CreateTerminalWorkspace { peer, .. } => Terminal(peer.clone()),
            Self::LoadTerminalEnvironments | Self::ConfigureTerminalProvider { .. } => {
                Local(AclService::Terminal)
            }
            Self::ConfigureWebOrigins { .. } => Local(AclService::Web),
            Self::OpenWebProxy { .. } | Self::CloseWebProxy { .. } => WebProxy,
            Self::RefreshVirtualNetworkAcl { provider }
            | Self::SetVirtualIpRule { provider, .. }
            | Self::SetSubnetRule { provider, .. } => VirtualAcl(*provider),
            #[cfg(all(feature = "host-runtime", target_os = "android"))]
            Self::ReconfirmSubnetRoute { .. } => VirtualNetwork,
            Self::SubnetConflicts(_)
            | Self::SetVirtualNetworkEnabled(_)
            | Self::SetVirtualNetworkPool { .. }
            | Self::ClaimVirtualIpConflict { .. }
            | Self::AdvertiseSubnetRoute { .. }
            | Self::WithdrawSubnetRoute { .. }
            | Self::ApproveSubnetRoute { .. }
            | Self::RevokeSubnetRoute { .. }
            | Self::AcceptSubnetRoute { .. }
            | Self::UnacceptSubnetRoute { .. } => VirtualNetwork,
            // Lifecycle, host-owned drafts and receipts stay with the owner.
            _ => return Class::Exclusive,
        })
    }
}

type LocalJob<T> = Pin<Box<dyn Future<Output = T>>>;

enum Event<T> {
    Dispatch(Dispatch<Action>),
    Completed(T),
    Closed,
}

/// Poll on the owning executor. Dropping the set releases all borrowed host
/// resources synchronously, including native client Arcs needed by close().
struct Driver<T> {
    receiver: UnboundedReceiver<Submission>,
    epoch: NodeEpoch,
    jobs: Vec<(Ticket, LocalJob<T>)>,
}

impl<T> Driver<T> {
    fn new(receiver: UnboundedReceiver<Submission>) -> Self {
        Self {
            receiver,
            epoch: NodeEpoch::default(),
            jobs: Vec::new(),
        }
    }

    #[cfg(any(windows, test, feature = "linux-gui", not(feature = "host-runtime")))]
    fn finish_shutdown(
        &mut self,
        commands: &mut CommandLoop<Action>,
        done: oneshot::Sender<Result<(), String>>,
        result: Result<(), String>,
    ) -> bool {
        if result.is_ok() {
            self.receiver.close();
            while let Ok(unread) = self.receiver.try_recv() {
                unread.action.reject();
            }
            let _ = done.send(result);
            return true;
        }
        // Nothing submitted during the shutdown decision should be replayed.
        // Reopen before sending the rejection so a user retry cannot be lost.
        for _ in 0..self.receiver.len() {
            if let Ok(unread) = self.receiver.try_recv() {
                unread.action.reject();
            }
        }
        if !commands.exit_only() {
            commands.resume_after_failed_shutdown();
        }
        let _ = done.send(result);
        false
    }

    fn sync_epoch(&mut self, epoch: NodeEpoch) {
        if self.epoch != epoch {
            self.jobs.clear();
            self.epoch = epoch;
        }
    }

    fn next(&mut self, commands: &mut CommandLoop<Action>) -> impl Future<Output = Event<T>> {
        // Release retired futures when constructing the select, even if a
        // snapshot or a feature completion wins before we are polled.
        self.sync_epoch(commands.epoch());
        poll_fn(move |cx| {
            // Admit a burst before dispatch, so quit supersedes queued work.
            // Include the complete backlog, but don't let a concurrent
            // producer keep us here indefinitely. One extra poll registers
            // the waker when the channel has just drained.
            let mut registered = false;
            for _ in 0..=self.receiver.len() {
                match self.receiver.poll_recv(cx) {
                    Poll::Ready(Some(Submission { scope, action })) => {
                        commands.submit(scope, action);
                        if self.epoch != commands.epoch() {
                            self.sync_epoch(commands.epoch());
                            break;
                        }
                    }
                    Poll::Ready(None) => {
                        commands.request_shutdown();
                        self.sync_epoch(commands.epoch());
                        return Poll::Ready(Event::Closed);
                    }
                    Poll::Pending => {
                        registered = true;
                        break;
                    }
                }
            }
            if let Some(dispatch) = commands.dispatch() {
                return Poll::Ready(Event::Dispatch(dispatch));
            }
            for index in 0..self.jobs.len() {
                if let Poll::Ready(result) = self.jobs[index].1.as_mut().poll(cx) {
                    let (ticket, _) = self.jobs.swap_remove(index);
                    if let Some(result) = commands.complete(ticket, result) {
                        return Poll::Ready(Event::Completed(result));
                    }
                    unreachable!("only current tickets are polled");
                }
            }
            if !registered {
                cx.waker().wake_by_ref();
            }
            Poll::Pending
        })
    }
}

#[cfg(not(any(
    feature = "host-runtime",
    all(target_arch = "wasm32", feature = "web-host")
)))]
pub use local::worker;

#[cfg(not(feature = "host-runtime"))]
pub(crate) mod local {
    use super::*;
    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    use nsh_core::prelude::spawn;
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    use wasm_bindgen_futures::spawn_local as spawn;

    static WORKER: OnceLock<Worker> = OnceLock::new();

    /// An adapter owns exactly one lease. Observe returns the next complete
    /// MembershipView projection and reports lease/network replacement, not
    /// ordinary cursor changes. Jobs must not write the UI snapshot directly.
    pub(crate) trait LocalHost: 'static {
        fn observe(&self) -> LocalJob<(Snapshot, bool)>;
        fn execute(&self, action: Action) -> LocalJob<Result<(), String>>;
        fn close(&self) -> LocalJob<Result<(), String>>;
    }

    struct Unavailable;

    impl LocalHost for Unavailable {
        fn observe(&self) -> LocalJob<(Snapshot, bool)> {
            Box::pin(std::future::pending())
        }

        fn execute(&self, _: Action) -> LocalJob<Result<(), String>> {
            Box::pin(async { Err("当前构建未启用后台节点。".into()) })
        }

        fn close(&self) -> LocalJob<Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    pub fn worker() -> &'static Worker {
        install(
            Unavailable,
            Snapshot {
                stage: Stage::Unavailable,
                message: "当前构建未启用后台节点。".into(),
                ..Snapshot::default()
            },
        )
    }

    pub(crate) fn install(host: impl LocalHost, initial: Snapshot) -> &'static Worker {
        WORKER.get_or_init(|| {
            let (sender, receiver) = unbounded_channel();
            let state = Arc::new(Mutex::new(initial));
            spawn(run(host, Driver::new(receiver), state.clone()));
            Worker { sender, state }
        })
    }

    async fn run(
        host: impl LocalHost,
        mut driver: Driver<Result<(), String>>,
        state: Arc<Mutex<Snapshot>>,
    ) {
        let mut commands = CommandLoop::new();
        let mut observation = host.observe();
        loop {
            let event = {
                let next = driver.next(&mut commands);
                let mut next = std::pin::pin!(next);
                poll_fn(|cx| {
                    // A replacement already observed by the adapter retires
                    // the old tickets before any ready reply can publish.
                    if let Poll::Ready(snapshot) = observation.as_mut().poll(cx) {
                        return Poll::Ready(Err(snapshot));
                    }
                    next.as_mut().poll(cx).map(Ok)
                })
                .await
            };
            let result = match event {
                Err((mut snapshot, replaced)) => {
                    if replaced {
                        commands.advance_epoch();
                    }
                    snapshot.scope = commands.epoch();
                    *state.lock().unwrap() = snapshot;
                    super::view_updates().send_replace(());
                    observation = host.observe();
                    continue;
                }
                Ok(Event::Dispatch(Dispatch::Start(ticket, action))) => {
                    driver.jobs.push((ticket, host.execute(action)));
                    continue;
                }
                Ok(Event::Dispatch(Dispatch::Owner(action))) => host.execute(action).await,
                Ok(Event::Dispatch(Dispatch::Shutdown(Action::Quit(done)))) => {
                    drop(observation);
                    if driver.finish_shutdown(&mut commands, done, host.close().await) {
                        break;
                    }
                    state.lock().unwrap().scope = commands.epoch();
                    super::view_updates().send_replace(());
                    observation = host.observe();
                    continue;
                }
                Ok(Event::Dispatch(Dispatch::Shutdown(_))) => unreachable!(),
                Ok(Event::Completed(result)) => result,
                Ok(Event::Closed) => {
                    drop(observation);
                    let _ = host.close().await;
                    break;
                }
            };
            if let Err(message) = result {
                state.lock().unwrap().message = message;
                super::view_updates().send_replace(());
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn local_adapter_observes_replacement_and_closes_without_a_runtime() {
        use std::{
            cell::Cell,
            rc::Rc,
            task::{Context, Waker},
        };

        #[derive(Default)]
        struct Host {
            observation: Cell<Option<bool>>,
            calls: Cell<u32>,
            finish: Cell<bool>,
        }

        impl LocalHost for Rc<Host> {
            fn observe(&self) -> LocalJob<(Snapshot, bool)> {
                let host = self.clone();
                Box::pin(poll_fn(move |_| {
                    let Some(replaced) = host.observation.take() else {
                        return Poll::Pending;
                    };
                    Poll::Ready((
                        Snapshot {
                            stage: Stage::Ready,
                            display_name: Some(if replaced { "new" } else { "renamed" }.into()),
                            ..Snapshot::default()
                        },
                        replaced,
                    ))
                }))
            }

            fn execute(&self, action: Action) -> LocalJob<Result<(), String>> {
                assert!(
                    matches!(action, Action::ClipboardEnabled(false)),
                    "old view dispatched"
                );
                self.calls.set(self.calls.get() + 1);
                let host = self.clone();
                Box::pin(poll_fn(move |_| {
                    if host.finish.get() {
                        Poll::Ready(Err("current job finished".into()))
                    } else {
                        Poll::Pending
                    }
                }))
            }

            fn close(&self) -> LocalJob<Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
        }

        let (sender, receiver) = unbounded_channel();
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let host = Rc::new(Host::default());
        host.observation.set(Some(true));
        let mut task = std::pin::pin!(run(host.clone(), Driver::new(receiver), state.clone(),));
        let mut cx = Context::from_waker(Waker::noop());
        let worker = Worker {
            sender,
            state: state.clone(),
        };
        let old = worker.observed_scope();
        worker.submit(old, Action::ClipboardEnabled(true)).unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(state.lock().unwrap().stage, Stage::Ready);
        assert_eq!(host.calls.get(), 0);
        let (done, mut reply) = oneshot::channel();
        let current = worker.observed_scope();
        assert_ne!(old, current);
        worker
            .submit(current, Action::ClipboardEnabled(false))
            .unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(host.calls.get(), 1);
        // A cursor update on the same lease must not retire an unrelated job.
        host.observation.set(Some(false));
        host.finish.set(true);
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(worker.observed_scope(), current);
        {
            let view = state.lock().unwrap();
            assert_eq!(view.display_name.as_deref(), Some("renamed"));
            assert_eq!(view.message, "current job finished");
        }
        let (receipt, mut stale) = oneshot::channel();
        worker
            .submit(
                old,
                Action::PrepareRecoveryFile {
                    passphrase: Default::default(),
                    receipt,
                },
            )
            .unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert!(stale.try_recv().unwrap().is_err());
        worker.submit(current, Action::Quit(done)).unwrap();
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert_eq!(reply.try_recv().unwrap(), Ok(()));
    }
}

#[cfg(all(target_os = "linux", feature = "linux-gui"))]
pub(super) mod linux {
    use super::{
        Action, Command, LocalApiAccessTier as Tier, NetcheckState, RuntimeMode, Snapshot, Stage,
        Submission, SubnetAcceptMode, Worker,
        linux_companion::{Companion, Launch},
        runtime,
    };
    use miocube_native::{client_host::HostLease, unix_local_api::companion::discover};
    use miocube_types::host_ipc::{
        ConfigEdit, GuestPhase, LocalApiPendingAction as Pending, LocalApiRequest as Request,
        LocalApiResponse as Response, LocalApiStage as Phase,
    };
    use std::{
        ffi::OsString,
        io,
        path::PathBuf,
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    use tokio::sync::{
        Notify,
        mpsc::{UnboundedReceiver, unbounded_channel},
    };

    pub(crate) struct LaunchOptions {
        pub base: PathBuf,
        socket: Option<PathBuf>,
        standalone: bool,
    }

    impl LaunchOptions {
        pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, &'static str> {
            let (mut base, mut socket, mut standalone) = (None, None, false);
            while let Some(arg) = args.next() {
                let target = match arg.to_str() {
                    Some("--standalone") if !standalone => {
                        standalone = true;
                        continue;
                    }
                    Some("--tray") | Some("--minimized") => {
                        continue;
                    }
                    Some("--data-dir") if base.is_none() => &mut base,
                    Some("--socket-path") if socket.is_none() => &mut socket,
                    Some(url)
                        if url.starts_with("miocube://")
                            || url.starts_with("miocube-onboarding://") =>
                    {
                        continue;
                    }
                    _ => {
                        return Err(
                            "用法：MioCube-Onboarding [--standalone | --socket-path 路径] [--data-dir 目录]",
                        );
                    }
                };
                let path = args
                    .next()
                    .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"--"))
                    .ok_or("请提供路径")?;
                *target = Some(std::path::absolute(path).map_err(|_| "无法解析路径")?);
            }
            if standalone && socket.is_some() {
                return Err("--standalone 与 --socket-path 不能同时使用");
            }
            let base = base
                .or_else(miocube_native::unix_local_api::user_data_dir)
                .ok_or("请指定 --data-dir")?;
            Ok(Self {
                base,
                socket,
                standalone,
            })
        }
    }

    pub(crate) static OPTIONS: OnceLock<LaunchOptions> = OnceLock::new();
    static EXIT: Notify = Notify::const_new();
    static DONE: AtomicBool = AtomicBool::new(false);
    pub fn request_exit() {
        EXIT.notify_one();
    }
    pub fn exit_ready() -> bool {
        DONE.load(Ordering::Acquire)
    }

    type View = Arc<Mutex<Snapshot>>;

    fn publish(view: &View, snapshot: Snapshot) {
        *view.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
        super::view_updates().send_replace(());
    }

    pub fn worker(base: PathBuf) -> &'static Worker {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        WORKER.get_or_init(|| {
            let (sender, receiver) = unbounded_channel();
            let state = View::default();
            let view = state.clone();
            let failed = state.clone();
            let thread = std::thread::Builder::new()
                .name("miocube-linux".into())
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt.block_on(run(base, receiver, view)),
                        Err(error) => publish(&failed, disconnected(error)),
                    }
                });
            if let Err(error) = thread {
                publish(&state, disconnected(error));
            }
            Worker { sender, state }
        })
    }

    fn mode(connected: bool) -> RuntimeMode {
        RuntimeMode::ServiceAttached {
            service_name: "miocube (UDS)".into(),
            pipe_connected: connected,
            agent_active: false,
            agent_session_id: None,
        }
    }

    fn disconnected(error: io::Error) -> Snapshot {
        Snapshot {
            stage: Stage::Unavailable,
            runtime_mode: mode(false),
            message: format!(
                "无法连接本机守护进程，未另启节点：{}",
                crate::sanitize_diagnostic_text(&error.to_string())
            ),
            ..Default::default()
        }
    }

    async fn resolve(base: &std::path::Path, managed: bool) -> io::Result<Launch> {
        let options = OPTIONS.get();
        let standalone = options.is_some_and(|o| o.standalone);
        let explicit = options.and_then(|o| o.socket.as_deref());
        let default = miocube_native::unix_local_api::user_data_dir();
        if explicit.is_some() {
            return Launch::resolve(explicit, standalone).await;
        }
        let local = miocube_native::unix_local_api::default_socket_path(base);
        let custom = default.as_deref() != Some(base);
        let local_present = || match local.symlink_metadata() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
        if custom && local_present()? {
            return Launch::resolve(Some(&local), standalone).await;
        }
        if managed {
            // Once discovery failed we may reattach, but never take a lease
            // just because a socket disappeared between two polls.
            let (link, _) = discover(None).await?.ok_or(io::ErrorKind::NotConnected)?;
            return Launch::resolve(Some(link.path()), standalone).await;
        }
        if !custom {
            return Launch::resolve(None, standalone).await;
        }
        if let Some((link, _)) = discover(None).await? {
            return Launch::resolve(Some(link.path()), standalone).await;
        }
        // The supervisor leases the profile just like the daemon; the existing
        // standalone worker separately owns base/node for the entire session.
        let lease = HostLease::acquire(base).map_err(|e| io::Error::other(e.to_string()))?;
        if local_present()? || discover(None).await?.is_some() {
            return Err(io::Error::other("启动期间检测到守护进程"));
        }
        Ok(Launch::Standalone(lease))
    }

    async fn run(base: PathBuf, mut rx: UnboundedReceiver<Submission>, view: View) {
        let base = OPTIONS.get().map_or(base, |o| o.base.clone());
        let mut managed = false;
        let attached = loop {
            let result = tokio::select! {
                _ = EXIT.notified() => { DONE.store(true,Ordering::Release); return; },
                result = resolve(&base, managed) => result,
            };
            match result {
                Ok(Launch::Attached(companion)) => break companion,
                Ok(Launch::Standalone(lease)) => {
                    match miocube_native::check_linux_desktop_profile(lease.directory()) {
                        Ok(()) => {
                            standalone(lease, rx, view).await;
                            return;
                        }
                        Err(error) => {
                            managed = true;
                            publish(&view, disconnected(error));
                        }
                    }
                }
                Err(error) => {
                    managed = true;
                    publish(&view, disconnected(error));
                }
            }
            let retry = tokio::time::sleep(Duration::from_secs(2));
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    _ = EXIT.notified() => { DONE.store(true,Ordering::Release); return; },
                    _ = &mut retry => break,
                    Some(unread) = rx.recv() => unread.action.reject(),
                }
            }
        };
        run_attached(attached, rx, view, &EXIT).await;
        DONE.store(true, Ordering::Release);
    }

    async fn run_attached(
        mut attached: Companion,
        mut rx: UnboundedReceiver<Submission>,
        view: View,
        exit: &Notify,
    ) {
        let period = Duration::from_secs(2);
        let mut clock = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut snapshot = tokio::select! {
            biased;
            _ = exit.notified() => {
                super::linux_feed::retire(&view);
                let _ = attached.exit(|| Ok(()));
                return;
            }
            next = project_attached(&mut attached, &view) => next,
        };
        publish(&view, snapshot.clone());
        // Linux 伴随模式下 UDS LocalAPI 暂未提供撤回已提交入网请求的 RPC；
        // 用户点击「取消申请」时在本地停止等待并退回 Stage::New，直到发起新操作或守护进程离开等待阶段。
        let mut join_cancelled = false;
        const LINUX_CANCEL_JOIN_NOTE: &str = "已取消加入申请（Linux 伴随模式下如请求已送达守护进程或管理员，无法从服务端撤回，当前已停止本地等待并返回首页）。";
        loop {
            let action = tokio::select! {
                biased;
                _ = exit.notified() => break,
                _ = clock.tick() => None,
                action = rx.recv() => match action {Some(a)=>Some(a),None=>break},
            };
            let action = match action {
                Some(Submission { scope, action })
                    if scope != attached.generation || attached.view().is_none() =>
                {
                    action.reject();
                    continue;
                }
                Some(submission) => Some(submission),
                None => None,
            };
            if matches!(
                &action,
                Some(Submission {
                    action: Action::Create(_)
                        | Action::CreateTeamWithPolicy { .. }
                        | Action::Join { .. }
                        | Action::Pair(_)
                        | Action::Retry
                        | Action::ResumeNetwork,
                    ..
                })
            ) {
                join_cancelled = false;
            }
            let conflict_query = match &action {
                Some(Submission {
                    action: Action::SubnetConflicts(query),
                    ..
                }) => Some(query.clone()),
                _ => None,
            };
            let local_cancel_join = matches!(
                &action,
                Some(Submission {
                    action: Action::CancelJoin,
                    ..
                })
            ) && attached
                .view()
                .is_some_and(|v| matches!(v.status.stage, Phase::Contacting | Phase::WaitingApproval));
            let result = if local_cancel_join {
                join_cancelled = true;
                snapshot.message = LINUX_CANCEL_JOIN_NOTE.into();
                None
            } else {
                match action {
                    // Once local delivery begins, finish it and report its receipt.
                    Some(submission)
                        if matches!(submission.action, Action::SaveRecoveryFile { .. }) =>
                    {
                        Some(dispatch(&mut attached, submission).await)
                    }
                    Some(submission) => tokio::select! {
                        biased;
                        _ = exit.notified() => break,
                        result = dispatch_command(&mut attached, &mut snapshot, submission) => Some(result),
                    },
                    None => None,
                }
            };
            let refresh = tokio::select! {
                biased;
                _ = exit.notified() => break,
                refresh = attached.refresh() => refresh,
            };
            if refresh.is_err() || attached.generation != snapshot.scope {
                super::linux_feed::retire(&view);
            }
            if let Err(error) = refresh {
                join_cancelled = false;
                snapshot = disconnected(error);
            } else {
                if let Some(query) = conflict_query {
                    snapshot.conflict_page = match &result {
                        Some(Ok(Response::SubnetConflicts { page }))
                            if page.revision == query.revision =>
                        {
                            Some((query, Arc::new(page.clone())))
                        }
                        _ => None,
                    };
                }
                let next = tokio::select! {
                    biased;
                    _ = exit.notified() => break,
                    next = project_attached(&mut attached, &view) => next,
                };
                snapshot = merge_reply(snapshot, next, result);
                if join_cancelled {
                    if matches!(snapshot.stage, Stage::Contacting | Stage::AwaitingApproval) {
                        snapshot.stage = Stage::New;
                        snapshot.code.clear();
                        snapshot.devices.clear();
                        snapshot.requests.clear();
                        if snapshot.message.is_empty() {
                            snapshot.message = LINUX_CANCEL_JOIN_NOTE.into();
                        }
                    } else {
                        join_cancelled = false;
                    }
                }
            }
            if *view.lock().unwrap_or_else(|e| e.into_inner()) != snapshot {
                publish(&view, snapshot.clone());
            }
        }
        rx.close();
        while let Ok(unread) = rx.try_recv() {
            unread.action.reject();
        }
        super::linux_feed::retire(&view);
        let _ = attached.exit(|| Ok(()));
    }

    fn merge_reply(
        snapshot: Snapshot,
        mut next: Snapshot,
        result: Option<Result<Response, String>>,
    ) -> Snapshot {
        let same = snapshot.scope == next.scope;
        if same {
            if next.stage == Stage::Ready {
                next.code = snapshot.code;
            }
            if matches!(next.stage, Stage::Ready | Stage::Recovery | Stage::Down) {
                next.netcheck = snapshot.netcheck;
            }
            next.custom_node_probe = snapshot.custom_node_probe;
            next.desktop_autostart_enabled = snapshot.desktop_autostart_enabled.or_else(|| {
                #[cfg(feature = "host-runtime")]
                {
                    miocube_native::windows_service::config::install_plan::query_desktop_autostart_enabled().ok()
                }
                #[cfg(not(feature = "host-runtime"))]
                {
                    None
                }
            });
            next.provider_acl = snapshot.provider_acl;
            next.conflict_page = snapshot.conflict_page;
            if next.web_origins.is_empty() {
                next.web_origins = snapshot.web_origins;
            }
            if next.terminal_provider.is_none() {
                next.terminal_provider = snapshot.terminal_provider;
            }
            next.terminal_environments = snapshot.terminal_environments;
            next.last_web_proxy = snapshot.last_web_proxy;
            next.last_created_terminal = snapshot.last_created_terminal;
            if next.acl_view().selected().is_none() {
                next.provider_acl = Default::default();
            }
            if result.is_none() || matches!(result, Some(Ok(Response::VirtualNetworkAcl { .. }))) {
                next.message = snapshot.message;
            }
        }
        match result.filter(|_| same) {
            Some(Ok(Response::Invitation { invitation_text })) if next.stage == Stage::Ready => {
                next.code = invitation_text.as_str().into()
            }
            Some(Ok(Response::Netcheck { report })) => next.netcheck = NetcheckState::Ready(report),
            Some(Ok(Response::TerminalEnvironments { environments })) => {
                next.terminal_environments = Some(environments);
            }
            Some(Ok(Response::TerminalProviderConfigured { config })) => {
                next.terminal_provider = Some(config.clone());
                next.host_features
                    .get_or_insert_with(Default::default)
                    .terminal_provider = Some(config);
            }
            Some(Ok(Response::WebOriginsConfigured { origins, .. })) => {
                next.web_origins = origins.clone();
                next.host_features
                    .get_or_insert_with(Default::default)
                    .web_origins = origins;
            }
            Some(Ok(Response::WebProxyOpened { session })) => {
                next.last_web_proxy = Some(session);
            }
            Some(Ok(Response::WebProxyClosed { .. })) => {
                next.last_web_proxy = None;
            }
            Some(Ok(Response::Error { message, .. })) | Some(Err(message)) => {
                next.message = crate::sanitize_diagnostic_text(&message)
            }
            _ => {}
        }
        next
    }

    async fn standalone(lease: HostLease, mut rx: UnboundedReceiver<Submission>, view: View) {
        let owner = runtime::standalone_worker(lease.directory().to_owned(), view.clone());
        loop {
            tokio::select! {
                biased;
                _ = EXIT.notified() => {}
                action = rx.recv() => {
                    if let Some(action) = action {
                        let _ = owner.submit(action.scope, action.action);
                        continue;
                    }
                }
            }
            let (done, closed) = tokio::sync::oneshot::channel();
            let _ = owner.submit(owner.observed_scope(), Action::Quit(done));
            match closed.await {
                Ok(Ok(())) => break,
                Ok(Err(_)) => {
                    // The owner published the cleanup failure and now accepts
                    // only a second, explicit exit. Never infer it from Stage.
                    if rx.is_closed() {
                        return;
                    }
                }
                Err(_) => {
                    publish(
                        &view,
                        disconnected(io::Error::other("独立节点未确认退出。")),
                    );
                    return;
                }
            }
        }
        drop(lease);
        DONE.store(true, Ordering::Release);
    }

    async fn project_attached(companion: &mut Companion, view: &View) -> Snapshot {
        use super::linux_feed;
        let next = project(companion);
        if !crate::notifications_v3::active(&next)
            || next.service_access_tier == Some(Tier::ReadOnly)
        {
            linux_feed::retire(view);
        } else if let Some((desktop, mount)) = linux_feed::probe(view).await
            && let Ok(session) = companion.notifications(desktop).await
        {
            linux_feed::attach(mount, session);
        }
        next
    }

    fn project(companion: &Companion) -> Snapshot {
        let Some(view) = companion.view() else {
            return disconnected(io::ErrorKind::NotConnected.into());
        };
        let status = &view.status;
        let stage = match status.stage {
            Phase::Unconfigured => Stage::New,
            Phase::Starting => Stage::Starting,
            Phase::Pairing => Stage::Pairing,
            Phase::Contacting => Stage::Contacting,
            Phase::WaitingApproval => Stage::AwaitingApproval,
            Phase::Joining => Stage::Saving,
            Phase::Rejected => Stage::Rejected,
            Phase::Running
                if status.pending_actions.iter().any(|a| {
                    matches!(
                        a,
                        Pending::RecoveryCardExport | Pending::ConfirmRecoveryCard
                    )
                }) =>
            {
                Stage::Recovery
            }
            Phase::Running => match status.guest_phase {
                Some(GuestPhase::Pending) => Stage::Contacting,
                Some(GuestPhase::Ended | GuestPhase::Expired) => Stage::GuestEnded,
                _ => Stage::Ready,
            },
            Phase::Down => Stage::Down,
            Phase::Removed => Stage::Removed,
            Phase::RestoringAuthorization => Stage::RestoringAuthorization,
        };
        let (devices, requests) = view
            .membership
            .as_ref()
            .map(|membership| {
                super::backend::membership_rows(&membership.devices, &membership.requests)
            })
            .unwrap_or_default();
        Snapshot {
            scope: companion.generation,
            administrator: view.membership.as_ref().is_some_and(|m| m.administrator),
            requests,
            notifications: status.notifications.clone(),
            runtime_mode: mode(true),
            service_access_tier: Some(status.access_tier),
            network_paused: stage == Stage::Down,
            code: if stage == Stage::Pairing && status.access_tier == Tier::Admin {
                view.pairing_text
                    .as_ref()
                    .map_or_else(String::new, |text| text.as_str().into())
            } else {
                String::new()
            },
            stage,
            guest_mode: status.guest_phase.is_some(),
            display_name: status.display_name.clone(),
            devices,
            has_device_alias: status.has_device_alias,
            host_features: (view.forwards.is_some()
                || view.serve_rules.is_some()
                || view.local_acl.is_some())
            .then(|| super::HostFeaturesSnapshot {
                forward_rules: view.forwards.clone(),
                serve_rules: view.serve_rules.clone(),
                local_acl: view.local_acl.clone(),
                ..Default::default()
            }),
            virtual_network: view.virtual_network.clone(),
            message: companion.hint().unwrap_or_default().into(),
            ..Default::default()
        }
    }

    async fn dispatch_command(
        companion: &mut Companion,
        snapshot: &mut Snapshot,
        submission: Submission,
    ) -> Result<Response, String> {
        if matches!(
            submission.action,
            Action::RefreshVirtualNetworkAcl { .. }
                | Action::SetVirtualIpRule { .. }
                | Action::SetSubnetRule { .. }
        ) {
            super::backend::daemon_acl(companion, snapshot, submission.action)
                .await
                .map_err(|error| error.to_string())?;
            let rules = snapshot
                .acl_view()
                .rules()
                .ok_or("请刷新当前提供者的访问规则。")?;
            return Ok(Response::VirtualNetworkAcl {
                snapshot: rules.clone(),
            });
        }
        dispatch(companion, submission).await
    }

    async fn dispatch(
        companion: &mut Companion,
        submission: Submission,
    ) -> Result<Response, String> {
        use Action::*;
        let Submission { scope, action } = submission;
        if scope != companion.generation || companion.view().is_none() {
            action.reject();
            return Err("节点或连接已变化，请刷新后重试。".into());
        }
        let tier = companion
            .view()
            .ok_or("连接已断开，请等待原服务恢复")?
            .status
            .access_tier;
        let alias = |value: String| (!value.is_empty()).then_some(value);
        let request = match action {
            Retry | RefreshVirtualNetwork => Request::Status,
            SubnetConflicts(query) => Request::SubnetConflicts { query },
            RunNetcheck => Request::Netcheck,
            PauseNetwork => Request::Down,
            ResumeNetwork => Request::Up,
            SaveAlias(alias) => Request::SetConfig(ConfigEdit::SetAlias { alias }),
            UseSystemName => Request::SetConfig(ConfigEdit::UseSystemName {}),
            Create(name) => Request::Init { alias: alias(name) },
            CreateTeamWithPolicy {
                display_name,
                policy,
            } => {
                let init_resp = companion
                    .dispatch(
                        scope,
                        Request::Init {
                            alias: display_name.and_then(alias),
                        },
                    )
                    .await
                    .map_err(|_| "连接或权限已变化，请刷新后重试。".to_string())?;
                if let Some(policy) = policy {
                    return companion
                        .dispatch(scope, Request::NetworkPolicySet { policy })
                        .await
                        .map_err(|_| "网络策略保存失败，请刷新后重试。".to_string());
                }
                return Ok(init_resp);
            }
            SaveNetworkPolicy { policy, .. } => Request::NetworkPolicySet { policy },
            ResetNetworkPolicyOfficial => Request::NetworkPolicyResetOfficial,
            ProbeCustomNode { url, auth_token } => Request::ProbeCustomNode {
                url,
                token: auth_token.map(miocube_types::host_ipc::LocalApiSecret::from),
            },
            ClearCustomNodeProbe => Request::Status,
            SaveLocalNetworkPrefs(prefs) => Request::NetworkPrefsSet { prefs },
            SetDailySubprefs(subprefs) => Request::DailySubprefsSet {
                clipboard_allow_images: Some(subprefs.clipboard_allow_images),
                notification_sound_enabled: Some(subprefs.notification_sound_enabled),
                desktop_input_sync_lock_screen: Some(subprefs.desktop_input_sync_lock_screen),
            },
            SetDesktopAutostart(enabled) => {
                miocube_native::windows_service::install_plan::set_desktop_autostart_enabled(
                    enabled, None,
                )?;
                Request::Status
            }
            ReprobeMemberDirect { peer_id } => Request::ReprobeMemberDirect { peer: peer_id },
            Join {
                invitation,
                alias: name,
                precode,
            } => Request::Join {
                credential: invitation,
                alias: alias(name),
                precode,
            },
            Pair(name) => Request::PairStart { alias: alias(name) },
            CancelPair => Request::PairCancel,
            CancelJoin => {
                if companion
                    .view()
                    .is_some_and(|v| v.status.stage == Phase::Pairing)
                {
                    Request::PairCancel
                } else {
                    return Err(
                        "当前处于 Linux 伴随模式，如需清理或更换原网络配置，请在守护进程端重置节点目录后重试。"
                            .into(),
                    );
                }
            }
            RestartBackgroundService => {
                return Err(
                    "Linux 伴随模式下请使用 systemctl 或 miocube CLI 重启后台守护进程。".into(),
                );
            }
            PrepareRecoveryFile {
                passphrase,
                receipt,
            } => {
                let _ = receipt.send(companion.prepare_recovery(scope, passphrase).await);
                return Ok(Response::Ok);
            }
            SaveRecoveryFile {
                file,
                destination,
                receipt,
            } => {
                let _ = receipt.send(companion.save_recovery(scope, file, destination).await);
                return Ok(Response::Ok);
            }
            RecoverySaved => Request::AcknowledgeRecoverySaved,
            Invite => {
                if tier == Tier::ReadOnly {
                    return Err("仅可查看诊断信息，需要本机操作员权限。".into());
                }
                return companion
                    .ordinary_invitation(scope)
                    .await
                    .map_err(|_| "连接或权限已变化，请刷新后重试。".into());
            }
            Decide(applicant, request_id, true) => Request::ApproveRequest {
                applicant,
                request_id,
            },
            Decide(applicant, request_id, false) => Request::RejectRequest {
                applicant,
                request_id,
            },
            ClipboardEnabled(enabled) => Request::AclSetService {
                service: "clipboard".into(),
                enabled,
            },
            ClipboardAccess(peer, allowed) => Request::AclSetPeerRule {
                service: "clipboard".into(),
                peer,
                allowed,
            },
            SetLocalServiceEnabled { service, enabled } => Request::AclSetService {
                service: service.as_str().into(),
                enabled,
            },
            SetLocalServicePeerRule {
                service,
                peer,
                allowed,
            } => Request::AclSetPeerRule {
                service: service.as_str().into(),
                peer: peer.to_string(),
                allowed,
            },
            AddServeRule {
                target,
                label,
                allowed_peers,
            } => Request::ServeAdd {
                target,
                label,
                allowed_peers: allowed_peers.into_iter().map(|p| p.to_string()).collect(),
            },
            StartForward {
                peer,
                bind_addr,
                target,
                protocol,
            } => Request::ForwardAddBg {
                peer: peer.to_string(),
                bind_addr,
                target,
                protocol: protocol.as_str().into(),
            },
            StopForward { id } => Request::ForwardRemove { id },
            CreateTerminalWorkspace { peer, workspace } => {
                Request::CreateTerminalWorkspace { peer, workspace }
            }
            LoadTerminalEnvironments => Request::TerminalEnvironments,
            ConfigureTerminalProvider {
                directory,
                distribution,
                enabled,
            } => Request::ConfigureTerminalProvider {
                directory,
                distribution,
                enabled,
            },
            ConfigureWebOrigins {
                origins,
                trust_roots_pem,
            } => Request::ConfigureWebOrigins {
                origins,
                trust_roots_pem,
            },
            OpenWebProxy { peer, url } => Request::OpenWebProxy { peer, url },
            CloseWebProxy { id } => Request::CloseWebProxy { id },
            SetVirtualNetworkEnabled(enabled) => Request::SetVirtualNetworkEnabled { enabled },
            SetVirtualNetworkPool {
                ipv4_cidr,
                ipv6_ula,
            } => Request::SetVirtualNetworkPool {
                ipv4_cidr,
                ula_prefix: ipv6_ula,
            },
            AdvertiseSubnetRoute {
                cidr,
                route_id,
                label,
                backup_for,
                auto_approve,
                initial_rules,
                ..
            } => {
                if tier == Tier::ReadOnly {
                    return Err("仅可查看诊断信息，需要本机操作员权限。".into());
                }
                if auto_approve && tier != Tier::Admin {
                    return Err("此操作需要本机管理员权限。".into());
                }
                let offer_response = companion
                    .dispatch(
                        scope,
                        Request::AdvertiseSubnetRoute {
                            prefix: cidr,
                            label,
                            route_id,
                            backup_for_route_id: backup_for.clone(),
                        },
                    )
                    .await
                    .map_err(|_| "连接或权限已变化，请刷新后重试。".to_owned())?;
                if !auto_approve {
                    return Ok(offer_response);
                }
                let offer_id = match offer_response {
                    Response::SubnetOfferCreated { offer_id } => offer_id,
                    Response::Error { message, .. } => return Err(message),
                    other => return Ok(other),
                };
                let approve_response = companion
                    .dispatch(
                        scope,
                        Request::ApproveSubnetRoute {
                            offer_id,
                            approve_as_backup_for: backup_for,
                            priority: None,
                        },
                    )
                    .await
                    .map_err(|_| "连接或权限已变化，请刷新后重试。".to_owned())?;
                if initial_rules.is_empty() {
                    return Ok(approve_response);
                }
                let approved_route_id = match &approve_response {
                    Response::SubnetRouteApproved { route_id, .. } => route_id.clone(),
                    Response::Error { message, .. } => return Err(message.clone()),
                    _ => return Ok(approve_response),
                };
                for rule in initial_rules {
                    for peer in rule.peers {
                        let rule_response = companion
                            .dispatch(
                                scope,
                                Request::SetSubnetRule {
                                    provider: None,
                                    route_id: approved_route_id.clone(),
                                    peer,
                                    sub_prefix: rule.sub_prefix.clone(),
                                    selector: rule.selector.clone(),
                                    effect: Some(rule.effect),
                                },
                            )
                            .await
                            .map_err(|_| "连接或权限已变化，请刷新后重试。".to_owned())?;
                        if let Response::Error { message, .. } = rule_response {
                            return Err(message);
                        }
                    }
                }
                return Ok(approve_response);
            }
            WithdrawSubnetRoute { offer_id } => Request::WithdrawSubnetRoute { offer_id },
            ApproveSubnetRoute {
                offer_id,
                provider,
                route_id,
                priority,
                initial_rules,
            } => {
                if tier == Tier::ReadOnly {
                    return Err("仅可查看诊断信息，需要本机操作员权限。".into());
                }
                if tier != Tier::Admin {
                    return Err("此操作需要本机管理员权限。".into());
                }
                let approve_response = companion
                    .dispatch(
                        scope,
                        Request::ApproveSubnetRoute {
                            offer_id,
                            approve_as_backup_for: route_id,
                            priority,
                        },
                    )
                    .await
                    .map_err(|_| "连接或权限已变化，请刷新后重试。".to_owned())?;
                if initial_rules.is_empty() {
                    return Ok(approve_response);
                }
                let approved_route_id = match &approve_response {
                    Response::SubnetRouteApproved { route_id, .. } => route_id.clone(),
                    Response::Error { message, .. } => return Err(message.clone()),
                    _ => return Ok(approve_response),
                };
                for rule in initial_rules {
                    for peer in rule.peers {
                        let rule_response = companion
                            .dispatch(
                                scope,
                                Request::SetSubnetRule {
                                    provider,
                                    route_id: approved_route_id.clone(),
                                    peer,
                                    sub_prefix: rule.sub_prefix.clone(),
                                    selector: rule.selector.clone(),
                                    effect: Some(rule.effect),
                                },
                            )
                            .await
                            .map_err(|_| "连接或权限已变化，请刷新后重试。".to_owned())?;
                        if let Response::Error { message, .. } = rule_response {
                            return Err(message);
                        }
                    }
                }
                return Ok(approve_response);
            }
            RevokeSubnetRoute { offer_id } => Request::RevokeSubnetRoute { offer_id },
            AcceptSubnetRoute {
                route_id,
                mode,
                preferred_provider: None,
            } => Request::AcceptSubnetRoute {
                route_id,
                enabled: true,
                via6: mode == SubnetAcceptMode::Via6,
            },
            UnacceptSubnetRoute { route_id } => Request::AcceptSubnetRoute {
                route_id,
                enabled: false,
                via6: false,
            },
            _ => return Err("本机守护进程的 LocalAPI 不支持此操作，请使用 miocube CLI。".into()),
        };
        match (&request, tier) {
            (
                Request::Status
                | Request::Netcheck
                | Request::SubnetConflicts { .. }
                | Request::VirtualNetworkAcl { .. }
                | Request::TerminalEnvironments,
                _,
            ) => {}
            (_, Tier::ReadOnly) => return Err("仅可查看诊断信息，需要本机操作员权限。".into()),
            (
                Request::Init { .. }
                | Request::Join { .. }
                | Request::PairStart { .. }
                | Request::AcknowledgeRecoverySaved
                | Request::SetVirtualNetworkPool { .. }
                | Request::ApproveSubnetRoute { .. }
                | Request::RevokeSubnetRoute { .. }
                | Request::NetworkPolicySet { .. }
                | Request::NetworkPolicyResetOfficial,
                Tier::Operator,
            ) => return Err("此操作需要本机管理员权限。".into()),
            _ => {}
        }
        companion
            .dispatch(scope, request)
            .await
            .map_err(|_| "连接或权限已变化，请刷新后重试。".into())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use miocube_native::unix_local_api::{
            CancellationToken, UnixDaemonConfig, run_unix_daemon,
        };
        use tokio::sync::oneshot;

        async fn prepare(companion: &mut Companion) -> super::super::PreparedRecoveryFile {
            let (receipt, reply) = oneshot::channel();
            let submission = Submission {
                scope: companion.generation,
                action: Action::PrepareRecoveryFile {
                    passphrase: String::from("test-passphrase").into(),
                    receipt,
                },
            };
            dispatch(companion, submission).await.unwrap();
            reply.await.unwrap().unwrap()
        }

        async fn exit_during_netcheck(socket: &std::path::Path) {
            use miocube_native::local_frame::{read_raw_frame, write_raw_frame};
            use miocube_types::host_ipc::LocalApiEnvelope;
            use tokio::{
                io::AsyncReadExt,
                net::{UnixListener, UnixStream},
            };

            // Relay the real unconfigured snapshot and status preflight, then
            // hold Netcheck without a response until the companion has exited.
            let endpoint = socket.with_file_name("delay.sock");
            let listener = UnixListener::bind(&endpoint).unwrap();
            let exit = Notify::new();
            let relay = async {
                let (mut ui, _) = listener.accept().await.unwrap();
                let mut daemon = UnixStream::connect(socket).await.unwrap();
                for _ in 0..2 {
                    let (kind, frame) = read_raw_frame(&mut ui).await.unwrap();
                    write_raw_frame(&mut daemon, kind, &frame).await.unwrap();
                    let (kind, frame) = read_raw_frame(&mut daemon).await.unwrap();
                    write_raw_frame(&mut ui, kind, &frame).await.unwrap();
                }
                let (_, frame) = read_raw_frame(&mut ui).await.unwrap();
                let envelope: LocalApiEnvelope = serde_json::from_slice(&frame).unwrap();
                assert!(matches!(envelope.request, Request::Netcheck));
                exit.notify_one();
                assert_eq!(ui.read(&mut [0]).await.unwrap(), 0);
            };
            let desktop = async {
                let Launch::Attached(owner) =
                    Launch::resolve(Some(&endpoint), false).await.unwrap()
                else {
                    panic!("expected attached desktop")
                };
                let (tx, rx) = unbounded_channel();
                tx.send(Submission {
                    scope: owner.generation,
                    action: Action::RunNetcheck,
                })
                .unwrap();
                run_attached(owner, rx, View::default(), &exit).await;
                assert!(tx.is_closed());
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(relay, desktop);
            })
            .await
            .expect("exit must not wait for the control timeout");
            std::fs::remove_file(endpoint).unwrap();
        }

        #[tokio::test]
        async fn attached_creator_exports_locally_and_old_view_cannot_write_after_reconnect() {
            use std::{
                fs,
                time::{SystemTime, UNIX_EPOCH},
            };
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("miocube-uds-{}-{id}", std::process::id()));
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let socket = dir.join("run/api.sock");
            let launch = |name: &str| {
                let stop = CancellationToken::new();
                let task = tokio::spawn(run_unix_daemon(
                    UnixDaemonConfig {
                        data_dir: dir.join(name),
                        socket_path: socket.clone(),
                        operator_uid: None,
                    },
                    stop.clone(),
                ));
                (stop, task)
            };
            let wait = async || {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !socket.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            };
            let (stop, task) = launch("a");
            wait().await;
            exit_during_netcheck(&socket).await;
            let Launch::Attached(mut companion) =
                Launch::resolve(Some(&socket), false).await.unwrap()
            else {
                panic!()
            };
            let (mut pair_window, _) = discover(Some(&socket)).await.unwrap().unwrap();
            let Response::PairingStarted { pairing_text } = pair_window
                .call(Request::PairStart { alias: None })
                .await
                .unwrap()
            else {
                panic!("expected an active pairing");
            };
            let pairing_id = |value: &str| {
                miocube_native::invitation_pairing::PairingInfo::decode(value.as_bytes())
                    .unwrap()
                    .session_id()
            };
            let original = pairing_id(pairing_text.as_str());
            drop(pair_window);
            let Launch::Attached(mut reopened) =
                Launch::resolve(Some(&socket), false).await.unwrap()
            else {
                panic!("expected attached desktop");
            };
            let initial = project(&reopened);
            assert_eq!(initial.stage, Stage::Pairing);
            assert_eq!(pairing_id(&initial.code), original);
            reopened.refresh().await.unwrap();
            let refreshed = merge_reply(initial, project(&reopened), None);
            assert_eq!(pairing_id(&refreshed.code), original);
            assert!(matches!(
                reopened
                    .dispatch(reopened.generation, Request::PairCancel)
                    .await
                    .unwrap(),
                Response::Ok
            ));
            reopened.refresh().await.unwrap();
            assert!(
                merge_reply(refreshed, project(&reopened), None)
                    .code
                    .is_empty()
            );
            drop(reopened);
            companion.refresh().await.unwrap();
            let create = async |owner: &mut Companion, name: &str| {
                let submission = Submission {
                    scope: owner.generation,
                    action: Action::Create(name.into()),
                };
                assert!(matches!(
                    dispatch(owner, submission).await.unwrap(),
                    Response::Ok
                ));
                owner.refresh().await.unwrap();
                assert_eq!(project(owner).stage, Stage::Recovery);
            };
            create(&mut companion, "alpha").await;
            let scope = companion.generation;
            let network = companion.view().unwrap().status.network_id.unwrap();
            let save = async |owner: &mut Companion, destination: PathBuf| {
                let scope = owner.generation;
                let file = prepare(owner).await;
                let (receipt, reply) = oneshot::channel();
                dispatch(
                    owner,
                    Submission {
                        scope,
                        action: Action::SaveRecoveryFile {
                            file,
                            destination,
                            receipt,
                        },
                    },
                )
                .await
                .unwrap();
                reply.await.unwrap()
            };
            drop(prepare(&mut companion).await); // picker cancelled
            assert!(save(&mut companion, dir.clone()).await.is_err());
            companion.refresh().await.unwrap();
            assert!(
                companion
                    .view()
                    .unwrap()
                    .status
                    .pending_actions
                    .contains(&Pending::RecoveryCardExport)
            );
            let path = dir.join("card");
            save(&mut companion, path.clone()).await.unwrap();
            let card = miocube_native::recovery_card::RecoveryCard::import_encrypted(
                &fs::read_to_string(path).unwrap(),
                "test-passphrase",
            )
            .unwrap();
            assert_eq!(miocube_types::NetworkId::from(card.anchor()), network);
            assert!(
                companion
                    .view()
                    .unwrap()
                    .status
                    .pending_actions
                    .contains(&Pending::ConfirmRecoveryCard)
            );
            assert!(matches!(
                dispatch(
                    &mut companion,
                    Submission {
                        scope,
                        action: Action::RecoverySaved
                    }
                )
                .await
                .unwrap(),
                Response::Ok
            ));
            companion.refresh().await.unwrap();
            let mut old = project(&companion);
            assert_eq!(old.stage, Stage::Ready);
            assert!(old.administrator);
            assert_eq!(old.display_name.as_deref(), Some("alpha"));
            assert!(old.has_device_alias);
            let own = old.devices.iter().find(|row| row.own).unwrap();
            assert!(own.administrator);
            let provider = super::super::virtual_network_key(&own.id).unwrap();
            let read = Submission {
                scope: old.scope,
                action: Action::RefreshVirtualNetworkAcl {
                    provider: Some(provider),
                },
            };
            dispatch_command(&mut companion, &mut old, read)
                .await
                .unwrap();
            assert!(old.provider_acl.remote.is_none());
            assert_eq!(old.acl_view().rules().unwrap().provider, provider);
            old.acl_view().can_save(Some(provider)).unwrap();

            // The creator is the only member. Apply one rule and then hit a
            // non-member: the independently observed subset must be retained.
            use miocube_types::virtual_network::{
                VirtualNetworkRuleEffect, VirtualNetworkSelectorDto,
            };
            let write = Submission {
                scope: old.scope,
                action: Action::SetVirtualIpRule {
                    provider: Some(provider),
                    peers: vec![provider, miocube_types::VerifyingKeyId::from_bytes([7; 32])],
                    selector: VirtualNetworkSelectorDto {
                        proto: None,
                        port_start: None,
                        port_end: None,
                    },
                    effect: Some(VirtualNetworkRuleEffect::Deny),
                },
            };
            assert!(
                dispatch_command(&mut companion, &mut old, write)
                    .await
                    .is_err()
            );
            old.acl_view().can_save(Some(provider)).unwrap();
            let (mut observer, _) = discover(Some(&socket)).await.unwrap().unwrap();
            let Response::VirtualNetworkAcl { snapshot: rules } = observer
                .call(Request::VirtualNetworkAcl { provider: None })
                .await
                .unwrap()
            else {
                panic!("expected local ACL")
            };
            assert_eq!(old.acl_view().rules(), Some(&rules));
            assert!(rules.virtual_ip_rules.iter().any(|rule| {
                rule.peer == provider && rule.effect == VirtualNetworkRuleEffect::Deny
            }));
            drop(observer);
            let file = prepare(&mut companion).await;
            let saved = prepare(&mut companion).await;
            let super::super::RecoveryFileOrigin::Uds(saved_origin) = saved.origin else {
                panic!()
            };
            let saved_path = dir.join("saved-without-receipt");
            miocube_native::windows_service::user_bridge::write_recovery_card_file(
                &saved_path,
                &saved.ciphertext,
            )
            .unwrap();
            let saved = dispatch(
                &mut companion,
                Submission {
                    scope: old.scope,
                    action: Action::AddServeRule {
                        target: "127.0.0.1:8080".into(),
                        label: None,
                        allowed_peers: Vec::new(),
                    },
                },
            )
            .await
            .unwrap();
            assert!(matches!(saved, Response::Ok));
            companion.refresh().await.unwrap();
            let inventory = project(&companion).host_features.unwrap();
            let rules = inventory.serve_rules.unwrap();
            assert_eq!(rules.len(), 1);
            assert_eq!(
                rules[0].target,
                "127.0.0.1:8080".parse::<std::net::SocketAddr>().unwrap()
            );
            assert!(inventory.forward_rules.unwrap().is_empty());
            assert_eq!(inventory.local_acl.unwrap().services.len(), 9);
            assert!(matches!(
                dispatch(
                    &mut companion,
                    Submission {
                        scope: old.scope,
                        action: Action::UseSystemName,
                    }
                )
                .await
                .unwrap(),
                Response::Ok
            ));
            companion.refresh().await.unwrap();
            assert!(!project(&companion).has_device_alias);

            let mut invitation = None;
            for _ in 0..2 {
                let result = dispatch(
                    &mut companion,
                    Submission {
                        scope: old.scope,
                        action: Action::Invite,
                    },
                )
                .await;
                let Ok(Response::Invitation { invitation_text }) = &result else {
                    panic!("expected ordinary invitation");
                };
                use miocube_native::native_client::{ClientInvitation, NativeInvitationExt};
                let decoded =
                    ClientInvitation::decode(invitation_text.as_str().as_bytes()).unwrap();
                assert!(decoded.code().unwrap().is_none());
                invitation = Some(result);
            }
            stop.cancel();
            task.await.unwrap().unwrap();
            let error = companion
                .confirm_saved_recovery(old.scope, saved_origin)
                .await
                .unwrap_err();
            assert!(error.contains("文件已保存") && error.contains("未确认"));
            assert_eq!(fs::read_to_string(saved_path).unwrap(), saved.ciphertext);
            assert!(companion.view().is_none());
            let (stop, task) = launch("b");
            wait().await;
            companion.refresh().await.unwrap();
            create(&mut companion, "beta").await;
            let (receipt, reply) = oneshot::channel();
            let destination = dir.join("stale");
            assert!(
                dispatch(
                    &mut companion,
                    Submission {
                        scope: old.scope,
                        action: Action::SaveRecoveryFile {
                            file,
                            destination: destination.clone(),
                            receipt,
                        }
                    }
                )
                .await
                .is_err()
            );
            assert!(reply.await.unwrap().is_err());
            assert!(!destination.exists());
            assert!(
                dispatch(
                    &mut companion,
                    Submission {
                        scope: old.scope,
                        action: Action::SaveAlias("stale".into()),
                    }
                )
                .await
                .is_err()
            );
            companion.refresh().await.unwrap();
            assert_eq!(
                companion.view().unwrap().status.display_name.as_deref(),
                Some("beta")
            );
            assert!(
                companion
                    .view()
                    .unwrap()
                    .status
                    .pending_actions
                    .contains(&Pending::RecoveryCardExport)
            );
            save(&mut companion, dir.join("beta-card")).await.unwrap();
            let new_scope = companion.generation;
            assert!(matches!(
                dispatch(
                    &mut companion,
                    Submission {
                        scope: new_scope,
                        action: Action::RecoverySaved
                    }
                )
                .await
                .unwrap(),
                Response::Ok
            ));
            companion.refresh().await.unwrap();
            let mut replacement = project(&companion);
            assert_eq!(replacement.stage, Stage::Ready);
            let (mut cli, _) = discover(Some(&socket)).await.unwrap().unwrap();
            for request in [Request::Down, Request::Up] {
                assert!(matches!(cli.call(request).await.unwrap(), Response::Ok));
            }
            companion.refresh().await.unwrap();
            let restarted = project(&companion);
            assert_eq!(replacement.devices, restarted.devices);
            assert_ne!(replacement.scope, restarted.scope);
            replacement.netcheck = NetcheckState::Running;
            assert_eq!(
                merge_reply(replacement.clone(), restarted, None).netcheck,
                NetcheckState::Idle
            );
            assert!(matches!(
                cli.call(Request::Down).await.unwrap(),
                Response::Ok
            ));
            companion.refresh().await.unwrap();
            let paused = project(&companion);
            assert_eq!(paused.stage, Stage::Down);
            let report = dispatch(
                &mut companion,
                Submission {
                    scope: paused.scope,
                    action: Action::RunNetcheck,
                },
            )
            .await
            .unwrap();
            assert!(matches!(report, Response::Netcheck { .. }));
            companion.refresh().await.unwrap();
            let completed = merge_reply(paused, project(&companion), Some(Ok(report)));
            assert!(matches!(completed.netcheck, NetcheckState::Ready(_)));
            let mut current = completed.clone();
            for _ in 0..2 {
                companion.refresh().await.unwrap();
                current = merge_reply(current, project(&companion), None);
                assert_eq!(current.netcheck, completed.netcheck);
            }
            assert!(matches!(cli.call(Request::Up).await.unwrap(), Response::Ok));
            companion.refresh().await.unwrap();
            let resumed = merge_reply(current, project(&companion), None);
            assert_eq!(resumed.netcheck, NetcheckState::Idle);
            drop(cli);
            assert!(merge_reply(old, replacement, invitation).code.is_empty());
            stop.cancel();
            task.await.unwrap().unwrap();
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

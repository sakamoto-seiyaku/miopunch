use crate::diagnostics::DiagnosticError;
#[cfg(all(feature = "host-runtime", any(not(target_os = "android"), test)))]
use miocube_native::windows_service::user_bridge::UserControlClient;
#[cfg(all(feature = "host-runtime", any(windows, target_os = "android", test)))]
use miocube_native::{management_auth::NetworkAnchor, native_client::EndpointId};
use miocube_types::host_ipc::LocalApiAccessTier;
pub use miocube_types::host_ipc::{
    AclService, AclServiceSummary, ForwardProtocol, ForwardRuleSummary, GuestSummary,
    HostFeaturesSnapshot, LocalAclSnapshot, NetcheckReport, PrecodeState, PrecodeSummary,
    RemoteAclServiceSummary, RemoteAclSnapshot, ServeRuleProtocol, ServeRuleSummary,
    VerifyRecoveryOutcome,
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
use command_loop::{Class, Command, CommandLoop, Dispatch, NodeEpoch, Ticket};
#[cfg(feature = "host-runtime")]
mod runtime;
#[cfg(all(target_arch = "wasm32", feature = "web-host"))]
mod web_backend;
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
    #[cfg(feature = "host-runtime")]
    fn new(kind: OneShotSecretKind, id: DigestId, value: LocalApiSecret) -> Self {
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
}

#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    pub(crate) web: serde_json::Value,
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
    pub runtime_mode: RuntimeMode,
    pub(crate) service_access_tier: Option<LocalApiAccessTier>,
    pub network_paused: bool,
    pub guest_mode: bool,
    pub virtual_network: Option<VirtualNetworkStatusDto>,
    pub(crate) provider_acl: ProviderAcl,
    pub virtual_network_stale: bool,
    pub netcheck: NetcheckState,
    pub host_features: Option<HostFeaturesSnapshot>,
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
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) desktop_stream: crate::desktop_stream::ViewState,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    pub(crate) links: crate::links::Snapshot,
    pub clipboard: Option<crate::clipboard::Panel>,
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
    Standalone(miocube_native::native_client::RecoveryExportOrigin),
    #[cfg(any(not(target_os = "android"), test))]
    Service {
        connection: std::sync::Weak<UserControlClient>,
        origin: miocube_types::host_ipc::RecoveryExportOrigin,
        node: String,
        network: miocube_types::NetworkId,
    },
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
        cidr: String,
        label: Option<String>,
        backup_for: Option<String>,
    },
    WithdrawSubnetRoute {
        offer_id: DigestId,
    },
    ApproveSubnetRoute {
        offer_id: DigestId,
        route_id: Option<String>,
        priority: Option<u16>,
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
        allowed: bool,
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
    Invite,
    Deliver(String),
    Decide(String, String, bool),
    Manage(String, DeviceAction),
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
        std::sync::mpsc::Sender<Result<(), String>>,
    ),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    DesktopInput(crate::desktop_input::Action),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    DesktopStream(crate::desktop_stream::Action),
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    StartPing(NetworkAnchor, EndpointId),
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    StopPing(NetworkAnchor, EndpointId),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    StartThroughput(NetworkAnchor, EndpointId, LinkThroughputMode),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    StopThroughput(NetworkAnchor, EndpointId),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    MemberDataRelayEnabled(bool),
    #[cfg(windows)]
    ControlBackgroundService(bool),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Quit(oneshot::Sender<Result<(), String>>),
}

#[cfg(all(windows, feature = "host-runtime"))]
type ActiveClient = Arc<Mutex<backend::ActiveHandle>>;

pub struct Worker {
    pub sender: UnboundedSender<Action>,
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
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    MemberRelay,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    FileTask(String),
}

impl Command for Action {
    type Key = ObjectKey;

    fn class(&self) -> Class<ObjectKey> {
        use ObjectKey::*;
        Class::Object(match self {
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Self::Quit(_) => return Class::Shutdown,
            Self::SetRemoteProviderPolicy {
                provider, service, ..
            } => Remote(*provider, *service),
            Self::QueryRemoteProviderPolicies | Self::RefreshVirtualNetwork => {
                return Class::Refresh;
            }
            Self::RunNetcheck | Self::ClearOneShotSecret => return Class::Immediate,
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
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
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Self::DesktopStream(
                crate::desktop_stream::Action::HostEnabled(_)
                | crate::desktop_stream::Action::Access(..),
            ) => Local(AclService::DesktopStream),
            Self::AddServeRule { .. } => NewServe,
            Self::SetServeRuleEnabled { id, .. } | Self::RemoveServeRule { id } => {
                Serve(id.clone())
            }
            Self::StartForward { bind_addr, .. } => Bind(bind_addr.clone()),
            Self::StopForward { id } => Forward(id.clone()),
            Self::RefreshVirtualNetworkAcl { provider }
            | Self::SetVirtualIpRule { provider, .. }
            | Self::SetSubnetRule { provider, .. } => VirtualAcl(*provider),
            Self::SetVirtualNetworkEnabled(_)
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
    receiver: UnboundedReceiver<Action>,
    epoch: NodeEpoch,
    jobs: Vec<(Ticket, LocalJob<T>)>,
}

impl<T> Driver<T> {
    fn new(receiver: UnboundedReceiver<Action>) -> Self {
        Self {
            receiver,
            epoch: NodeEpoch::default(),
            jobs: Vec::new(),
        }
    }

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    fn finish_shutdown(
        &mut self,
        commands: &mut CommandLoop<Action>,
        done: oneshot::Sender<Result<(), String>>,
        result: Result<(), String>,
    ) -> bool {
        if result.is_ok() {
            self.receiver.close();
            let _ = done.send(result);
            return true;
        }
        // Nothing submitted during the shutdown decision should be replayed.
        // Reopen before sending the rejection so a user retry cannot be lost.
        for _ in 0..self.receiver.len() {
            if self.receiver.try_recv().is_err() {
                break;
            }
        }
        commands.resume_after_failed_shutdown();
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
                    Poll::Ready(Some(action)) => {
                        commands.submit(self.epoch, action);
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
                Err((snapshot, replaced)) => {
                    if replaced {
                        commands.advance_epoch();
                    }
                    *state.lock().unwrap() = snapshot;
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

        struct Host(Rc<Cell<bool>>);

        impl LocalHost for Host {
            fn observe(&self) -> LocalJob<(Snapshot, bool)> {
                if self.0.replace(false) {
                    Box::pin(async {
                        (
                            Snapshot {
                                stage: Stage::Ready,
                                ..Snapshot::default()
                            },
                            true,
                        )
                    })
                } else {
                    Box::pin(std::future::pending())
                }
            }

            fn execute(&self, _: Action) -> LocalJob<Result<(), String>> {
                let local = self.0.clone();
                Box::pin(async move {
                    assert!(!local.get());
                    std::future::pending().await
                })
            }

            fn close(&self) -> LocalJob<Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
        }

        let (sender, receiver) = unbounded_channel();
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let mut task = std::pin::pin!(run(
            Host(Rc::new(Cell::new(true))),
            Driver::new(receiver),
            state.clone(),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        sender.send(Action::ClipboardEnabled(true)).unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(state.lock().unwrap().stage, Stage::Ready);
        let (done, mut reply) = oneshot::channel();
        sender.send(Action::Quit(done)).unwrap();
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert_eq!(reply.try_recv().unwrap(), Ok(()));
    }
}

#[cfg(all(target_os = "linux", feature = "linux-gui"))]
pub(super) mod linux {
    use super::{
        Action, Device, LocalApiAccessTier as Tier, NetcheckState, RuntimeMode, Snapshot, Stage,
        SubnetAcceptMode, Worker,
        linux_companion::{Companion, Launch},
        runtime,
    };
    use miocube_native::{client_host::HostLease, unix_local_api::companion::discover};
    use miocube_types::host_ipc::{
        ConfigEdit, GuestPhase, LocalApiPendingAction as Pending, LocalApiRequest as Request,
        LocalApiResponse as Response, LocalApiStage as Phase, MemberRoleDto,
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
                .or_else(|| std::env::home_dir().map(|p| p.join(".local/share/miocube")))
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
        let default = std::env::home_dir().map(|p| p.join(".local/share/miocube"));
        if explicit.is_some() {
            return Launch::resolve(explicit, standalone).await;
        }
        let local = base.join("localapi.sock");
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

    async fn run(base: PathBuf, mut rx: UnboundedReceiver<Action>, view: View) {
        let base = OPTIONS.get().map_or(base, |o| o.base.clone());
        let mut managed = false;
        let mut attached = loop {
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
            tokio::select! {
                _ = EXIT.notified() => { DONE.store(true,Ordering::Release); return; },
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
            }
            while rx.try_recv().is_ok() {}
        };
        let mut clock = tokio::time::interval(Duration::from_secs(2));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous = attached.generation;
        let mut snapshot = project(&attached);
        publish(&view, snapshot.clone());
        loop {
            let action = tokio::select! {
                biased;
                _ = EXIT.notified() => break,
                _ = clock.tick() => None,
                action = rx.recv() => match action {Some(a)=>Some(a),None=>break},
            };
            if let Some(Action::RefreshVirtualNetworkAcl { provider }) = &action {
                snapshot.provider_acl.begin_read(*provider);
            }
            let update = async {
                let result = match action {
                    Some(a) => Some(dispatch(&mut attached, a).await),
                    None => None,
                };
                let refresh = attached.refresh().await;
                (result, refresh)
            };
            let (result, refresh) = tokio::select! {
                biased;
                _ = EXIT.notified() => break,
                outcome = update => outcome,
            };
            if let Err(error) = refresh {
                snapshot = disconnected(error);
                while rx.try_recv().is_ok() {}
            } else {
                let mut next = project(&attached);
                if previous == attached.generation {
                    next.code = snapshot.code;
                    next.netcheck = snapshot.netcheck;
                    next.provider_acl = snapshot.provider_acl;
                    if result.is_none() {
                        next.message = snapshot.message;
                    }
                } else {
                    previous = attached.generation;
                    while rx.try_recv().is_ok() {}
                }
                match result {
                    Some(Ok(Response::PairingStarted { pairing_text }))
                        if next.stage == Stage::Pairing =>
                    {
                        next.code = pairing_text.as_str().into()
                    }
                    Some(Ok(Response::Invitation { invitation_text }))
                        if next.stage == Stage::Ready =>
                    {
                        next.code = invitation_text.as_str().into()
                    }
                    Some(Ok(Response::VirtualNetworkAcl { snapshot: rules }))
                        if next.acl_view().selected() == Some(rules.provider) =>
                    {
                        next.provider_acl.rules = Some(rules);
                        next.provider_acl.freshness = super::AclFreshness::Current;
                    }
                    Some(Ok(Response::Netcheck { report })) => {
                        next.netcheck = NetcheckState::Ready(report)
                    }
                    Some(Ok(Response::Error { message, .. })) | Some(Err(message)) => {
                        next.message = crate::sanitize_diagnostic_text(&message)
                    }
                    _ => {}
                }
                snapshot = next;
            }
            publish(&view, snapshot.clone());
        }
        let _ = attached.exit(|| Ok(()));
        DONE.store(true, Ordering::Release);
    }

    async fn standalone(lease: HostLease, mut rx: UnboundedReceiver<Action>, view: View) {
        let owner = runtime::worker(lease.directory().to_owned());
        let mut clock = tokio::time::interval(Duration::from_millis(150));
        let mut closing = false;
        loop {
            tokio::select! {
                biased;
                _ = EXIT.notified() => {
                    closing = true;
                    let stage = owner.state.lock().unwrap_or_else(|e|e.into_inner()).stage.clone();
                    match stage {
                        Stage::New | Stage::Down | Stage::Unavailable => break,
                        Stage::Pairing => {let _ = owner.sender.send(Action::CancelPair);}
                        _ => {let _ = owner.sender.send(Action::PauseNetwork);}
                    }
                }
                _ = clock.tick() => {
                    let snapshot = owner.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if closing && matches!(snapshot.stage,Stage::Down | Stage::New | Stage::Unavailable) { break; }
                    if snapshot.last_error.is_some() {closing = false;}
                    publish(&view,snapshot);
                }
                action = rx.recv(), if !closing => {
                    let Some(action) = action else {break};
                    if owner.sender.send(action).is_err() {break;}
                }
            }
        }
        DONE.store(true, Ordering::Release);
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
        let mut devices = Vec::new();
        if let Some(id) = status.node_id {
            devices.push(Device {
                id: id.to_string(),
                display_name: status.alias.clone(),
                own: true,
                administrator: false,
            });
        }
        devices.extend(view.peers.iter().map(|peer| Device {
            id: peer.node_id.to_string(),
            display_name: peer.alias.clone(),
            own: false,
            administrator: peer.role == MemberRoleDto::Administrator,
        }));
        Snapshot {
            runtime_mode: mode(true),
            service_access_tier: Some(status.access_tier),
            network_paused: stage == Stage::Down,
            stage,
            guest_mode: status.guest_phase.is_some(),
            display_name: status.alias.clone(),
            devices,
            has_device_alias: status.alias.is_some(),
            host_features: view
                .forwards
                .as_ref()
                .map(|entries| super::HostFeaturesSnapshot {
                    forward_rules: Some(entries.clone()),
                    ..Default::default()
                }),
            virtual_network: view.virtual_network.clone(),
            message: companion.hint().unwrap_or_default().into(),
            ..Default::default()
        }
    }

    async fn dispatch(companion: &mut Companion, action: Action) -> Result<Response, String> {
        use Action::*;
        let tier = companion
            .view()
            .ok_or("连接已断开，请等待原服务恢复")?
            .status
            .access_tier;
        let alias = |value: String| (!value.is_empty()).then_some(value);
        let request = match action {
            Retry | RefreshVirtualNetwork => Request::Status,
            RunNetcheck => Request::Netcheck,
            RefreshVirtualNetworkAcl { provider } => Request::VirtualNetworkAcl { provider },
            PauseNetwork => Request::Down,
            ResumeNetwork => Request::Up,
            SaveAlias(alias) => Request::SetConfig(ConfigEdit::SetAlias { alias }),
            Create(name) => Request::Init { alias: alias(name) },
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
            RecoverySaved => Request::AcknowledgeRecoverySaved,
            Invite => Request::InviteOneTime,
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
                label,
                backup_for,
            } => Request::AdvertiseSubnetRoute {
                prefix: cidr,
                label,
                route_id: None,
                backup_for_route_id: backup_for,
            },
            WithdrawSubnetRoute { offer_id } => Request::WithdrawSubnetRoute { offer_id },
            ApproveSubnetRoute {
                offer_id,
                route_id,
                priority,
            } => Request::ApproveSubnetRoute {
                offer_id,
                approve_as_backup_for: route_id,
                priority,
            },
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
            (Request::Status | Request::Netcheck | Request::VirtualNetworkAcl { .. }, _) => {}
            (_, Tier::ReadOnly) => return Err("仅可查看诊断信息，需要本机操作员权限。".into()),
            (
                Request::Init { .. }
                | Request::Join { .. }
                | Request::PairStart { .. }
                | Request::AcknowledgeRecoverySaved
                | Request::SetVirtualNetworkPool { .. }
                | Request::ApproveSubnetRoute { .. }
                | Request::RevokeSubnetRoute { .. },
                Tier::Operator,
            ) => return Err("此操作需要本机管理员权限。".into()),
            _ => {}
        }
        companion
            .dispatch(companion.generation, request)
            .await
            .map_err(|_| "连接或权限已变化，请刷新后重试。".into())
    }
}

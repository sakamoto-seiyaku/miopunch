use crate::diagnostics::DiagnosticError;
pub use miocube_types::host_ipc::{
    AclService, AclServiceSummary, ForwardProtocol, ForwardRuleSummary, GuestSummary,
    HostFeaturesSnapshot, LocalAclSnapshot, NetcheckReport, PrecodeState, PrecodeSummary,
    RemoteAclServiceSummary, RemoteAclSnapshot, ServeRuleProtocol, ServeRuleSummary,
    VerifyRecoveryOutcome,
};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
use miocube_types::links::LinkThroughputMode;
use miocube_types::{DigestId, NodeId, device::DeviceAction, host_ipc::LocalApiSecret};
#[cfg(not(feature = "host-runtime"))]
use miocube_types::{NetworkId as NetworkAnchor, NodeId as EndpointId};
#[cfg(all(feature = "host-runtime", any(windows, test)))]
use miopunch_native_probe::{management_auth::NetworkAnchor, native_client::EndpointId};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};
#[cfg(not(feature = "host-runtime"))]
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::{mpsc::UnboundedSender, oneshot};
#[cfg(feature = "host-runtime")]
pub(crate) mod backend;
#[cfg(feature = "host-runtime")]
mod runtime;
#[cfg(all(test, feature = "host-runtime"))]
pub(crate) use backend::stage_from_status;
#[cfg(feature = "host-runtime")]
pub use runtime::worker;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Device {
    pub id: String,
    pub display_name: Option<String>,
    pub own: bool,
    pub administrator: bool,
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
        config: &miopunch_native_probe::windows_service::config::ServiceConfig,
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

#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    pub stage: Stage,
    pub runtime_mode: RuntimeMode,
    pub network_paused: bool,
    pub netcheck: NetcheckState,
    pub host_features: Option<HostFeaturesSnapshot>,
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
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) files: crate::shares::Snapshot,
    #[cfg(windows)]
    pub external_share: u64,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) desktop_input: crate::desktop_input::ViewState,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) desktop_stream: crate::desktop_stream::ViewState,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) links: crate::links::Snapshot,
    pub clipboard: Option<crate::clipboard::Panel>,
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
    Pairing,
    Contacting,
    AwaitingApproval,
    Saving,
    Rejected,
    Ready,
    Removed,
    GuestEnded,
}

pub(crate) const RECOVERY_PASSPHRASE_REQUIRED: &str = "请输入口令以加密恢复卡。";

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))]
pub enum RecoveryCardSource {
    File(PathBuf),
    Pasted(LocalApiSecret),
}

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))] // The offline worker only acknowledges shutdown.
pub enum Action {
    PauseNetwork,
    ResumeNetwork,
    RunNetcheck,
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
    ExportRecovery {
        path: PathBuf,
        passphrase: LocalApiSecret,
        receipt: Option<oneshot::Sender<Result<(), String>>>,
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
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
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
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    StartPing(NetworkAnchor, EndpointId),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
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

#[cfg(not(feature = "host-runtime"))]
pub fn worker() -> &'static Worker {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (sender, mut actions) = unbounded_channel();
        std::thread::spawn(move || {
            while let Some(action) = actions.blocking_recv() {
                if let Action::Quit(done) = action {
                    let _ = done.send(Ok(()));
                    break;
                }
            }
        });
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot {
                stage: Stage::Unavailable,
                message: "当前构建未启用后台节点。".into(),
                ..Snapshot::default()
            })),
        }
    })
}

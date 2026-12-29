//! Session 0 Host Service <-> Session N User Companion multi-connection
//! Zero-HoL IPC bridge (server + client).
//!
//! - **Conn #1 (`PipeRole::UserCompanion`)**: Control RPC & streaming events
//!   (`LinkThroughput` samples/results) holding the single-per-console-session
//!   `LeaseKind::UserCompanion` lease and per-window input suspensions.
//! - **Conn #2 (`PipeRole::UserViewer`)**: Dedicated per-attempt Viewer Media
//!   Proxy forwarding 64 KiB fragmented video, Opus audio,
//!   hardware cursor updates, display topology, route telemetry, and
//!   `ViewerEvent` / `SendCtrlAltDel`, with shadow `HeldControls` cleanup on
//!   abrupt companion disconnect.
//! - **Conn #3 (`PipeRole::UserCollab`)**: Clipboard, desktop drag and private notifications.
//! - **Conn #4 (`PipeRole::UserFileData`)**: Interactive-user file storage.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use miocube_core::connection_coordinator::connection_diagnostic::LinkLogStatus;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    sync::{Notify, Semaphore, mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

/// Re-exported cancellation token and peer key for cross-crate service-attachment harnesses.
pub use p2panda_core::VerifyingKey;
pub use tokio_util::sync::CancellationToken as UserBridgeCancellationToken;
use tracing::{debug, info, warn};

use super::{
    agent_bridge::AgentBridgeHub,
    agent_protocol::{AgentCursorUpdate, decode_cursor_update, encode_cursor_update},
    collab_bridge::{
        CollabAttachment, CollabConn, CollabHub, CollabSubsystemHandler, NotificationService,
    },
    collab_clipboard::{ServiceClipboardHost, companion_capability},
    collab_files::{ERR_NO_INTERACTIVE_COMPANION, FileDataReader, ServiceFileDataHub},
    collab_proto::{CAP_CLIPBOARD_V1, CollabControl},
    config::{NodeDirectory, ServiceConfig, resolve_node_directory},
    ipc::{
        AuthenticatedCompanion, BinaryChannelKind, CliPrivilegeTier, ControlMessage, FrameKind,
        FrameReader, HANDSHAKE_TIMEOUT, IPC_VERSION, IpcError, IpcFrame, MAX_FRAME_BYTES,
        MAX_HELLO_FRAME_BYTES, PipeRole, UserCompanionWelcome, ValidatedPipeClient, WRITE_TIMEOUT,
        check_pipe_client_session, complete_user_server_handshake_with_registration,
        write_control_with_timeout, write_frame_with_timeout, write_json_frame_with_timeout,
    },
    leases::{ConnectionLeaseGuard, LeaseKind, LeaseRegistry},
    media_mux::{
        AudioIn, EpochScope, MediaEgress, MediaOut, MediaReceiver, MediaWire, ScopedFrame,
        SessionScope, TrackScope, VideoPacket, VideoQueue,
    },
    user_protocol::{
        DesktopInputStatusDto, DeviceConfirmation, FileReceiveFolderDto, FileShareStatusDto,
        FileTaskStatusDto, MAX_PENDING_USER_RPCS, MemberLinksDto, MemberPingDto, PingAction,
        PingReading, ServiceClipboardSnapshot, ServiceDeviceDto, ServiceDiagnosticsSnapshot,
        ServiceFilesSnapshot, ServiceNodeStage, ServiceRuntimeSnapshot, ServiceUiSnapshot,
        SessionReply, SessionRequest, ThroughputResultDto, ThroughputSampleDto,
        USER_CONTROL_EVENT_CAPACITY, USER_VIEWER_AUDIO_CAPACITY, USER_VIEWER_CONTROL_CAPACITY,
        USER_VIEWER_VIDEO_CAPACITY, UserControlEnvelope, UserControlEvent, UserControlRequest,
        UserControlResponse, UserControlServerMessage, UserViewerClientMessage, UserViewerOpenInfo,
        UserViewerServerMessage, ViewerCommandEnvelope, ViewerOpen, ViewerOpened, join_request_dto,
        member_role, membership_stage, required_control_tier,
    },
};
#[cfg(windows)]
use crate::local_api::{
    ApiResult, LocalApiFileOperation, LocalApiHostFuture, LocalApiHostHooks, LocalApiHostNode,
    LocalApiInitialization,
};
use crate::{
    client_host::HostLease,
    desktop_stream::{
        AudioStreamReceiver, Frame, HeldControls, InputCapabilities, PROTOCOL_VERSION, Viewer,
        ViewerAudioEvent, ViewerCapabilities, ViewerEvent, ViewerInput, ViewerInputIntent,
        ViewerMediaEvent, ViewerVideo, cursor_sync::CursorUpdate,
    },
    desktop_stream_wire::{
        AudioFrame, AudioHostState, KeyframeReason, StreamIssue, StreamSettings, ViewerPresentation,
    },
    file_transfer::{FileError, FileFuture, FileSource, FileState, tree_relative_path},
    invitation_pairing::PairingInfo,
    local_api::{self, LocalApiLiveClient, archive, host_features},
    manual_admission::AdmissionRequest,
    native_client::{
        ClientError, ClientInvitation, DeviceAlias, NativeClient, NativeClientRuntime,
        NativeHostCapabilities, RecoveryExportOrigin, RecoverySaveConflict, ViewScope,
    },
    native_clipboard::ClipboardCapabilityProbe,
    native_pairing::{NativePairing, PairingProfile, PairingReceipt},
    path_selection::MemberPathKind,
    service_policy::{GuestInvitation, Service, ServiceAccess},
    system_clipboard::ClipboardHost,
};
#[cfg(windows)]
use miocube_types::host_ipc::{
    LocalApiErrorCode as ApiCode, LocalApiRequest as ApiRequest, LocalApiResponse as ApiResponse,
    LocalApiStage as ApiStage,
};

use miocube_types::host_ipc::{
    AclService, LinkLogStatusDto, LinkLogWriterState, LocalApiAccessTier, LocalApiErrorCode,
    NodeRunId, RemoteProviderPolicyDto,
};

const CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_URGENT_TIMEOUT: Duration = Duration::from_secs(2);
const RECOVERY_EXPORT_UPGRADE_REQUIRED: &str =
    "upgrade_required: 请更新 MioCube 用户界面和后台服务以导出加密恢复卡。";
const VIEWER_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
const VIEWER_SUSPEND_TIMEOUT: Duration = Duration::from_secs(5);
const VIEWER_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const VIEWER_CLOSE_ROUND_TRIP_TIMEOUT: Duration = Duration::from_secs(1);
const SERVICE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
pub(super) const CONTROL_URGENT_CAPACITY: usize = 16;
const MAX_VIEWER_CONNECTIONS: usize = 8;
const MAX_CONTROL_HANDSHAKES: usize = 2;
const ROUTE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_LOG_EXPORT_BYTES: usize = 256 * 1024;
const MAX_LOG_EXPORT_BYTES: usize = 1024 * 1024;

pub(crate) fn permits_control_request(
    tier: LocalApiAccessTier,
    request: &UserControlRequest,
) -> bool {
    super::ipc::access_tier_allows(tier, required_control_tier(request))
}

async fn read_redacted_service_log(
    path: Option<&Path>,
    max_bytes: Option<usize>,
) -> Result<String, String> {
    let path = path.ok_or("当前没有可导出的服务日志。")?;
    let limit = max_bytes
        .unwrap_or(DEFAULT_LOG_EXPORT_BYTES)
        .min(MAX_LOG_EXPORT_BYTES);
    let read = async {
        let mut file = tokio::fs::File::open(path).await?;
        let len = file.metadata().await?.len();
        let start = len.saturating_sub(limit as u64);
        file.seek(io::SeekFrom::Start(start)).await?;
        let mut bytes = zeroize::Zeroizing::new(Vec::new());
        file.take(len - start).read_to_end(&mut bytes).await?;
        // A truncated first line might contain only the value of a sensitive field.
        let bytes = if start > 0 {
            bytes
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(&[][..], |newline| &bytes[newline + 1..])
        } else {
            bytes.as_slice()
        };
        Ok::<_, io::Error>(redact_service_log(bytes, limit))
    };
    read.await.map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            "当前服务日志文件不存在。".to_owned()
        } else {
            format!("无法读取当前服务日志：{error}")
        }
    })
}

fn redact_service_log(bytes: &[u8], limit: usize) -> String {
    const SENSITIVE: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "pwd=",
        "token",
        "bearer",
        "authorization",
        "secret",
        "credential",
        "recovery card",
        "recovery_card",
        "recovery-card",
        "recoverycard",
        "miocube-recovery",
        "api_key",
        "private_key",
    ];
    let mut text = String::new();
    for raw in bytes.split_inclusive(|&byte| byte == b'\n') {
        let line = std::str::from_utf8(raw).ok();
        let line = line.filter(|line| {
            let lower = zeroize::Zeroizing::new(line.to_ascii_lowercase());
            !SENSITIVE.iter().any(|marker| lower.contains(*marker))
                && !line.split("://").skip(1).any(|rest| {
                    rest.split(|c: char| "/?#\"'<>".contains(c) || c.is_whitespace())
                        .next()
                        .is_some_and(|authority| authority.contains('@'))
                })
        });
        let replacement = if raw.ends_with(b"\n") {
            "[redacted]\n"
        } else {
            "[redacted]"
        };
        let line = line.unwrap_or(replacement);
        if text.len() + line.len() > limit {
            break;
        }
        text.push_str(line);
    }
    text
}

/// Explicit rejection returned when `SetClipboardEnabled(true)` is requested in
/// Windows Host Service mode without an interactive Conn #3 clipboard host.
pub const SERVICE_CLIPBOARD_UNAVAILABLE: &str = "剪贴板共享需要已连接的交互式用户伴随进程。";

/// Writes a recovery card exported by Session 0 inside the Medium-IL User
/// Companion process with private permissions and parent-directory fsync.
pub fn write_recovery_card_file(path: &Path, card_text: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    crate::native_files::write_private(path, card_text.as_bytes())?;
    crate::native_files::sync_directory(parent)
}

// =============================================================================
// Pluggable Server Backends (Production NativeClient + Cross-Platform Tests)
// =============================================================================

/// Control-plane backend executed inside Session 0 for Conn #1 RPC requests.
pub trait UserControlBackend: Send + Sync {
    fn handle_request<'a>(
        &'a self,
        request: UserControlRequest,
        runtime: ServiceRuntimeSnapshot,
        event_tx: mpsc::Sender<UserControlServerMessage>,
        conn_cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>>;

    /// Host adapters that can identify the live provider may allow an operator
    /// to use its explicit key as well as the implicit local-provider form.
    fn handle_request_at_tier<'a>(
        &'a self,
        request: UserControlRequest,
        tier: LocalApiAccessTier,
        runtime: ServiceRuntimeSnapshot,
        event_tx: mpsc::Sender<UserControlServerMessage>,
        conn_cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
        if tier != LocalApiAccessTier::Admin
            && matches!(
                request,
                UserControlRequest::WithdrawSubnetRoute { .. }
                    | UserControlRequest::SetVirtualIpRule {
                        provider: Some(_),
                        ..
                    }
                    | UserControlRequest::SetSubnetRule {
                        provider: Some(_),
                        ..
                    }
            )
        {
            return Box::pin(async {
                local_api::error(
                    LocalApiErrorCode::PermissionDenied,
                    "cannot verify that this virtual-network target belongs to the local provider",
                )
                .into()
            });
        }
        self.handle_request(request, runtime, event_tx, conn_cancel)
    }

    /// Synchronous, non-blocking emergency desktop-input release invoked on
    /// the priority bypass path before any queued async RPC.
    fn force_release_desktop_input(&self);
}

/// Failure detail returned when opening a remote viewer stream over Conn #2 fails.
#[derive(Clone, Debug)]
pub struct UserViewerOpenFailure {
    pub issue: Option<StreamIssue>,
    pub message: String,
    pub retryable: bool,
}

impl UserViewerOpenFailure {
    pub fn from_client_error(err: &ClientError) -> Self {
        let message = err.to_string();
        let typed = crate::desktop_stream::stream_issue_from_error(err);
        let issue = if typed != StreamIssue::Connection {
            Some(typed)
        } else if message.contains("denied") || message.contains("permission") {
            Some(StreamIssue::Denied)
        } else if message.contains("busy") {
            Some(StreamIssue::Busy)
        } else {
            Some(StreamIssue::Connection)
        };
        let retryable = matches!(
            issue,
            Some(StreamIssue::Interrupted | StreamIssue::Connection | StreamIssue::Busy)
        );
        Self {
            issue,
            message,
            retryable,
        }
    }
}

/// Abstract remote video/control receiver bridged over Conn #2.
pub trait ProxiedViewerVideo: Send {
    fn next_event<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ViewerMediaEvent>> + Send + 'a>>;
}

/// Abstract remote audio receiver bridged over Conn #2.
pub trait ProxiedViewerAudio: Send {
    fn next_event<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ViewerAudioEvent>> + Send + 'a>>;
}

/// Abstract remote input/control writer bridged over Conn #2.
pub trait ProxiedViewerInput: Send {
    fn send<'a>(
        &'a mut self,
        event: ViewerEvent,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

    fn update_settings<'a>(
        &'a mut self,
        settings: StreamSettings,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

    fn set_audio_enabled<'a>(
        &'a mut self,
        enabled: bool,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

    fn request_keyframe<'a>(
        &'a mut self,
        media_epoch: u64,
        reason: KeyframeReason,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

    fn release_and_finish<'a>(
        &'a mut self,
        held: &'a HeldControls,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;
}

pub type RouteSampler = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Option<(MemberPathKind, Option<u64>)>> + Send>>
        + Send
        + Sync,
>;

/// Live remote viewer session returned by [`UserViewerSessionOpener::open`].
pub struct ProxiedViewerSession {
    pub inputs: InputCapabilities,
    pub video_capture: crate::desktop_stream::VideoCaptureKind,
    pub audio_capture: crate::desktop_stream::AudioCaptureKind,
    pub info: UserViewerOpenInfo,
    pub video: Box<dyn ProxiedViewerVideo>,
    pub audio: Box<dyn ProxiedViewerAudio>,
    pub input: Box<dyn ProxiedViewerInput>,
    pub route_sampler: Option<RouteSampler>,
}

/// Opens a remote `DesktopStream` viewer session on behalf of Conn #2.
pub trait UserViewerSessionOpener: Send + Sync {
    fn open_with_capabilities<'a>(
        &'a self,
        peer: VerifyingKey,
        settings: StreamSettings,
        _caps: ViewerCapabilities,
        input_intent: ViewerInputIntent,
    ) -> Pin<
        Box<dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>> + Send + 'a>,
    > {
        match input_intent {
            ViewerInputIntent::Interactive => self.open(peer, settings),
            ViewerInputIntent::ViewOnly => {
                Box::pin(std::future::ready(Err(UserViewerOpenFailure {
                    issue: Some(StreamIssue::Denied),
                    message: "viewer opener does not support view-only sessions".into(),
                    retryable: false,
                })))
            }
        }
    }

    fn open<'a>(
        &'a self,
        peer: VerifyingKey,
        settings: StreamSettings,
    ) -> Pin<
        Box<dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>> + Send + 'a>,
    >;
}

impl ProxiedViewerVideo for ViewerVideo {
    fn next_event<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ViewerMediaEvent>> + Send + 'a>> {
        Box::pin(ViewerVideo::next_event(self))
    }
}

impl ProxiedViewerAudio for AudioStreamReceiver {
    fn next_event<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ViewerAudioEvent>> + Send + 'a>> {
        Box::pin(AudioStreamReceiver::next_event(self))
    }
}

impl ProxiedViewerInput for ViewerInput {
    fn send<'a>(
        &'a mut self,
        event: ViewerEvent,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(ViewerInput::send(self, event))
    }

    fn update_settings<'a>(
        &'a mut self,
        settings: StreamSettings,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(ViewerInput::update_settings(self, settings))
    }

    fn set_audio_enabled<'a>(
        &'a mut self,
        enabled: bool,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(ViewerInput::set_audio_enabled(self, enabled))
    }

    fn request_keyframe<'a>(
        &'a mut self,
        media_epoch: u64,
        reason: KeyframeReason,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(ViewerInput::request_keyframe(self, media_epoch, reason))
    }

    fn release_and_finish<'a>(
        &'a mut self,
        held: &'a HeldControls,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(ViewerInput::release_and_finish(self, held))
    }
}

impl ProxiedViewerSession {
    pub fn from_native_viewer(viewer: Viewer) -> Self {
        let info = UserViewerOpenInfo {
            rotation: viewer.ready().rotation,
            session_id: viewer.session_id(),
            media_epoch: viewer.initial_media_epoch(),
            audio_epoch: viewer.initial_audio_epoch(),
            audio_state: viewer.audio_state(),
            host_muted: viewer.host_muted(),
            codec: viewer.codec(),
            supported_codecs: viewer.ready().supported_codecs.clone(),
            encoder_name: viewer.encoder_name().map(str::to_owned),
            frame_size: viewer.frame_size(),
            displays: viewer.displays().clone(),
            initial_route: viewer.route(),
        };
        let ready = viewer.ready().clone();
        let (video, input, audio) = viewer.into_parts_with_audio();
        Self {
            inputs: ready.inputs,
            video_capture: ready.video_capture,
            audio_capture: ready.audio_capture,
            info,
            video: Box::new(video),
            audio: Box::new(audio),
            input: Box::new(input),
            route_sampler: None,
        }
    }
}

// =============================================================================
// Production Session 0 Node Host (`ServiceNodeHost`)
// =============================================================================

// The reply lane identifies the authenticated Conn #1, not just its PID.
// Keep the last token per peer to reject replay, without keeping the pipe alive.
struct ControlThroughput {
    owner: mpsc::WeakSender<UserControlServerMessage>,
    token: u64,
    stop: CancellationToken,
}

impl ControlThroughput {
    fn belongs_to(&self, tx: &mpsc::Sender<UserControlServerMessage>) -> bool {
        self.owner
            .upgrade()
            .is_some_and(|owner| owner.same_channel(tx))
    }
}

struct ServiceNodeState {
    client: Option<Arc<NativeClient>>,
    pairing: Option<NativePairing>,
    pairing_transition: bool,
    onboarding_busy: bool,
    onboarding_cancel: Option<CancellationToken>,
    shutting_down: bool,
    invitation: Option<ClientInvitation>,
    lease: Option<Arc<HostLease>>,
    suspension_task: Option<tokio::task::JoinHandle<()>>,
    throughput_tasks: tokio::task::JoinSet<()>,
    throughput_runs: HashMap<iroh::EndpointId, ControlThroughput>,
    last_error: Option<String>,
    opening_existing: bool,
    suspended: bool,
    node_work: Option<ServiceNodeWork>,
}

impl ServiceNodeState {
    fn current_pairing_text(&self) -> Result<Option<String>, ClientError> {
        if self.onboarding_busy || self.opening_existing || self.shutting_down {
            return Ok(None);
        }
        let Some(pairing) = &self.pairing else {
            return Ok(None);
        };
        Ok(pairing
            .current_information()?
            .map(|info| info.text())
            .transpose()?)
    }
}

type InitialAdmission = oneshot::Receiver<Result<(), String>>;

// Cache only idle projections, scoped to this node lifetime. Transport
// diagnostics change independently of task revisions during active sends.
struct IdleFileRows {
    runtime: Weak<NativeClientRuntime>,
    revision: (u64, u64),
    shares: Vec<FileShareStatusDto>,
    tasks: Vec<FileTaskStatusDto>,
}

#[derive(Default)]
struct FileRowsCache(Mutex<Option<Arc<IdleFileRows>>>);

impl FileRowsCache {
    fn project(
        &self,
        runtime: &Arc<NativeClientRuntime>,
    ) -> (Vec<FileShareStatusDto>, Vec<FileTaskStatusDto>) {
        let files = &runtime.files;
        let revision = files.share_revision();
        let cached = self.0.lock().unwrap().clone();
        if let Some(rows) = cached
            && rows.revision == revision
            && rows.runtime.ptr_eq(&Arc::downgrade(runtime))
        {
            return (rows.shares.clone(), rows.tasks.clone());
        }
        let shares: Vec<_> = files
            .share_status()
            .iter()
            .map(FileShareStatusDto::from)
            .collect();
        let tasks: Vec<_> = files
            .tasks
            .status()
            .iter()
            .map(FileTaskStatusDto::from)
            .collect();
        let idle = tasks
            .iter()
            .all(|task| !task.state.active() && task.transport.is_none());
        let next = (idle && files.share_revision() == revision).then(|| {
            Arc::new(IdleFileRows {
                runtime: Arc::downgrade(runtime),
                revision,
                shares: shares.clone(),
                tasks: tasks.clone(),
            })
        });
        *self.0.lock().unwrap() = next;
        (shares, tasks)
    }
}

/// Only the observation, never the network probe, is inside this lock.
#[derive(Default)]
struct LinkSamples(tokio::sync::Mutex<u64>);

impl LinkSamples {
    async fn read(&self, client: &NativeClient) -> (u64, crate::native_member_links::MemberLinks) {
        let mut serial = self.0.lock().await;
        let links = client.member_links().await;
        *serial += 1;
        (*serial, links)
    }
}

struct ServiceNodeWork {
    samples: Arc<LinkSamples>,
    run_id: NodeRunId,
    file_rows: Arc<FileRowsCache>,
    cancel: CancellationToken,
    _cancel_on_drop: tokio_util::sync::DropGuard,
    task: tokio::task::JoinHandle<()>,
}

impl ServiceNodeWork {
    fn start(
        client: &Arc<NativeClient>,
        host: &ServiceNodeHost,
        invitation: Option<ClientInvitation>,
    ) -> (Self, Option<InitialAdmission>) {
        let cancel = host.shutdown.child_token();
        let host = host.self_ref.clone();
        let mut changes = client.state_changes();
        let run_id = NodeRunId(rand::random());
        let active = LocalApiLiveClient {
            run_id,
            client: Arc::clone(client),
            cancel: cancel.clone(),
        };
        let (initial_request, initial_result) = match invitation {
            Some(invitation) => {
                let (send, receive) = oneshot::channel();
                (Some((invitation, send)), Some(receive))
            }
            None => (None, None),
        };
        let task = tokio::spawn(async move {
            if let Some((invitation, send)) = initial_request {
                let result = tokio::select! {
                    biased;
                    _ = active.cancel.cancelled() => return,
                    result = active.client.request_admission(&invitation) => result,
                };
                let _ = send.send(result.map(|_| ()).map_err(|error| error.to_string()));
            }
            // Admission, replacement and migration may make desktop services
            // eligible after installation, even with no companion polling.
            let desktop = async {
                loop {
                    tokio::select! {
                        biased;
                        _ = active.cancel.cancelled() => break,
                        result = changes.changed() => if result.is_err() { break },
                    }
                    let Some(host) = host.upgrade() else { break };
                    host.ensure_desktop_hosts(&active.client).await;
                }
            };
            tokio::join!(local_api::start_node_work(active.clone()), desktop);
        });
        (
            Self {
                run_id,
                samples: Arc::default(),
                file_rows: Arc::default(),
                _cancel_on_drop: cancel.clone().drop_guard(),
                cancel,
                task,
            },
            initial_result,
        )
    }

    async fn stop(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

/// Connection-local high water marks make a late Start harmless even when a
/// Stop overtook it in the concurrent RPC executor.
#[derive(Default)]
struct PingSessions(tokio::sync::Mutex<HashMap<iroh::EndpointId, PingSession>>);

struct PingSession {
    run_id: NodeRunId,
    token: u64,
    latest: Arc<Mutex<Option<PingReading>>>,
    worker: Option<tokio::task::JoinHandle<()>>,
    stop: CancellationToken,
}

impl Drop for PingSession {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl PingSessions {
    async fn dispatch(
        &self,
        active: LocalApiLiveClient,
        samples: Arc<LinkSamples>,
        connection: CancellationToken,
        peer: iroh::EndpointId,
        token: u64,
        action: PingAction,
    ) -> local_api::ApiResult<SessionReply> {
        let run_id = active.run_id;
        let stale = || local_api::error(LocalApiErrorCode::Conflict, "stale Ping session");
        let mut runs = self.0.lock().await;
        if active.cancel.is_cancelled() || connection.is_cancelled() || token == 0 {
            return Err(stale());
        }
        runs.retain(|_, run| run.run_id == run_id);
        if !runs.contains_key(&peer) && runs.len() >= MAX_PENDING_USER_RPCS {
            return Err(local_api::error(
                LocalApiErrorCode::Busy,
                "too many Ping peers",
            ));
        }
        if matches!(action, PingAction::Latest) && !runs.contains_key(&peer) {
            return Err(stale());
        }
        let run = runs.entry(peer).or_insert_with(|| PingSession {
            run_id,
            token: 0,
            latest: Arc::default(),
            worker: None,
            stop: CancellationToken::new(),
        });
        if token < run.token
            || matches!(action, PingAction::Latest) && (token != run.token || run.worker.is_none())
        {
            return Err(stale());
        }
        if token > run.token || matches!(action, PingAction::Stop) {
            run.stop.cancel();
            if let Some(worker) = run.worker.take() {
                let _ = worker.await;
            }
            if token > run.token {
                run.latest = Arc::default();
                run.token = token;
            }
            if matches!(action, PingAction::Start) {
                run.stop = connection.child_token();
                let stop = run.stop.clone();
                let latest = run.latest.clone();
                run.worker = Some(tokio::spawn(async move {
                    let client = active.client;
                    let rounds = miocube_core::maintenance_policy::run_ping_rounds(
                        &stop,
                        || async {
                            let ping = client.ping_member(peer).await;
                            let (sample, links) = samples.read(&client).await;
                            PingReading {
                                sample,
                                ping: (&ping).into(),
                                links: (&links).into(),
                            }
                        },
                        |reading| *latest.lock().unwrap() = Some(reading),
                    );
                    tokio::select! {
                        biased;
                        _ = active.cancel.cancelled() => {}
                        _ = rounds => {}
                    }
                }));
            }
        } else if run.worker.is_none() {
            return Err(stale());
        }
        let latest = run.latest.lock().unwrap().clone();
        Ok(SessionReply::Ping {
            run_id,
            token,
            latest,
        })
    }
}

impl ServiceNodeHost {
    async fn session_request(
        &self,
        request: SessionRequest,
        runtime: ServiceRuntimeSnapshot,
        pings: Arc<PingSessions>,
        connection: CancellationToken,
    ) -> local_api::ApiResult<SessionReply> {
        let run_id = match &request {
            SessionRequest::Snapshot => {
                let (snapshot, sample) = self
                    .build_ui_snapshot(runtime)
                    .await
                    .map_err(local_api::failed("could not read the node"))?;
                return Ok(SessionReply::Snapshot {
                    snapshot: Box::new(snapshot),
                    sample,
                });
            }
            SessionRequest::Ping { run_id, .. } | SessionRequest::Device { run_id, .. } => *run_id,
        };
        let stale = || {
            local_api::error(
                LocalApiErrorCode::Conflict,
                "node restarted; refresh the view",
            )
        };
        let (active, samples) = {
            let state = self.state.lock().unwrap();
            let work = state
                .node_work
                .as_ref()
                .filter(|w| w.run_id == run_id)
                .ok_or_else(stale)?;
            (
                LocalApiLiveClient {
                    client: state.client.clone().ok_or_else(stale)?,
                    run_id,
                    cancel: work.cancel.clone(),
                },
                work.samples.clone(),
            )
        };
        let result = match request {
            SessionRequest::Snapshot => unreachable!(),
            SessionRequest::Ping {
                peer,
                token,
                action,
                ..
            } => {
                let peer = crate::protocol_types::endpoint_id(peer).map_err(|_| {
                    local_api::error(LocalApiErrorCode::InvalidArgument, "invalid Ping peer")
                })?;
                pings
                    .dispatch(active, samples, connection, peer, token, action)
                    .await?
            }
            SessionRequest::Device { action, .. } => {
                let client = active.client;
                let id = |operation: miocube_types::DigestId| {
                    p2panda_core::Hash::from_bytes(*operation.as_bytes())
                };
                let contact = |peer| {
                    crate::protocol_types::endpoint_id(peer)
                        .map(iroh::EndpointAddr::new)
                        .map_err(|_| {
                            local_api::error(
                                LocalApiErrorCode::InvalidArgument,
                                "invalid confirmation peer",
                            )
                        })
                };
                let view = match action {
                    DeviceConfirmation::List => client.device_operations().await,
                    DeviceConfirmation::Confirm { operation } => {
                        client.confirm_device_operation(id(operation)).await
                    }
                    DeviceConfirmation::Request { operation, peer } => {
                        client
                            .request_device_confirmation(id(operation), contact(peer)?)
                            .await
                    }
                    DeviceConfirmation::Collect { operation, peer } => {
                        client
                            .collect_device_result(id(operation), contact(peer)?)
                            .await
                    }
                }
                .map_err(local_api::failed(
                    "could not process the device confirmation",
                ))?;
                SessionReply::Device { run_id, view }
            }
        };
        if self.run_id() != Some(run_id) {
            return Err(stale());
        }
        Ok(result)
    }
}

struct OnboardingOpGuard<'a> {
    host: &'a ServiceNodeHost,
    _lease: Option<Arc<HostLease>>,
    released: bool,
}

#[derive(PartialEq)]
enum OnboardingKind {
    StartPairing,
    Initialize,
    ReplacePairing,
}

enum ServiceInitialization {
    Create(
        Option<DeviceAlias>,
        Option<miocube_types::network_policy::NetworkAccessPolicy>,
    ),
    Join(ClientInvitation, Option<DeviceAlias>),
    Guest(GuestInvitation),
}

impl ServiceInitialization {
    fn invitation(&self) -> Option<ClientInvitation> {
        match self {
            Self::Join(invitation, _) => Some(invitation.clone()),
            _ => None,
        }
    }

    async fn open(
        self,
        dir: &Path,
        host: NativeHostCapabilities,
    ) -> Result<NativeClient, ClientError> {
        let bind = Ipv4Addr::UNSPECIFIED;
        match self {
            Self::Create(alias, policy) => {
                host.create_with_policy(dir, bind, Default::default(), alias.as_ref(), policy)
                    .await
            }
            Self::Join(invitation, alias) => {
                host.join(dir, &invitation, bind, Default::default(), alias.as_ref())
                    .await
            }
            Self::Guest(invitation) => host.join_guest(dir, &invitation, bind).await,
        }
    }
}

#[derive(Debug)]
enum InitializationFailure {
    Existing(PathBuf),
    Inspect(io::Error),
    Conflict(String),
    Cancelled,
    Open(ClientError),
}

impl InitializationFailure {
    fn into_message(self) -> String {
        match self {
            Self::Existing(dir) => {
                format!("{} 中已有节点状态，请重开或恢复已有节点", dir.display())
            }
            Self::Inspect(error) => format!("无法检查节点状态：{error}"),
            Self::Conflict(message) => message,
            Self::Cancelled => "操作已取消".to_owned(),
            Self::Open(error) => error.to_string(),
        }
    }

    fn into_api_failure(
        self,
        open_failed: impl FnOnce(ClientError) -> local_api::Failure,
    ) -> local_api::Failure {
        match self {
            Self::Existing(_) => local_api::error(
                LocalApiErrorCode::Conflict,
                "saved node state exists; reopen or recover it before onboarding",
            ),
            Self::Inspect(error) => {
                local_api::failed("could not inspect the saved node")(error.into())
            }
            Self::Conflict(_) => local_api::error(
                LocalApiErrorCode::Conflict,
                "the node already exists or is changing state",
            ),
            Self::Cancelled => {
                local_api::error(LocalApiErrorCode::Cancelled, "onboarding cancelled")
            }
            Self::Open(error) => open_failed(error),
        }
    }
}

impl<'a> OnboardingOpGuard<'a> {
    fn new(host: &'a ServiceNodeHost, lease: Option<Arc<HostLease>>) -> Self {
        Self {
            host,
            _lease: lease,
            released: false,
        }
    }

    fn release(&mut self, state: &mut ServiceNodeState) {
        state.onboarding_busy = false;
        state.onboarding_cancel = None;
        state.pairing_transition = false;
        self.released = true;
        self.host.onboarding_done.notify_waiters();
    }
}

impl Drop for OnboardingOpGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            let host = self.host;
            self.release(&mut host.state.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }
}

/// Keep one advertised handler across enable/disable cycles. The native relay
/// owns the current host and its render queue, so the hub must not keep it alive.
struct ServiceClipboardBridge {
    node_host: Weak<ServiceNodeHost>,
    host: Mutex<Weak<ServiceClipboardHost>>,
    toggle: tokio::sync::Mutex<()>,
}

impl CollabSubsystemHandler for ServiceClipboardBridge {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_CLIPBOARD_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        // Bind the transport even before its first clipboard baseline arrives.
        if attachment
            .conn
            .capabilities()
            .iter()
            .any(|cap| cap == CAP_CLIPBOARD_V1)
            && let Some(host) = self.host.lock().unwrap().upgrade()
        {
            host.on_attach(attachment);
        }
        if let Some(client) = self
            .node_host
            .upgrade()
            .and_then(|host| host.active_client())
        {
            client.notify_service_sync();
        }
    }

    fn on_detach(&self, bridge_id: u64, reason: &str) {
        if let Some(host) = self.host.lock().unwrap().upgrade() {
            host.on_detach(bridge_id, reason);
        }
        if let Some(client) = self
            .node_host
            .upgrade()
            .and_then(|host| host.active_client())
        {
            client.notify_service_sync();
        }
    }

    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        let host = self.host.lock().unwrap().upgrade();
        host.is_some_and(|host| host.handle_message(bridge_id, conn, message))
    }
}

struct ApprovedCompanionShare {
    hub: Arc<ServiceFileDataHub>,
    backend: Arc<dyn crate::native_file_transfer::ExternalFileTransferBackend>,
    share_id: String,
    entry: u32,
    path: PathBuf,
    owner: CancellationToken,
}

impl Drop for ApprovedCompanionShare {
    fn drop(&mut self) {
        self.hub
            .release_share_entry(std::mem::take(&mut self.share_id), self.entry);
    }
}

struct CompanionShareSource {
    approval: Arc<ApprovedCompanionShare>,
    manifest: Vec<crate::native_file_transfer::DragEntry>,
}

impl CompanionShareSource {
    async fn describe(
        approval: Arc<ApprovedCompanionShare>,
    ) -> Result<(crate::native_file_transfer::DragFile, Arc<Self>), IpcError> {
        let (descriptor, manifest) = approval
            .hub
            .describe_share_entry(&approval.share_id, approval.entry, &approval.path)
            .await?;
        Ok((descriptor, Arc::new(Self { approval, manifest })))
    }
}

impl crate::native_file_transfer::DragSource for CompanionShareSource {
    fn open(&self, _index: usize, entry: Option<u64>, size: u64) -> Box<dyn FileSource + Send> {
        Box::new(CompanionSendSource {
            approval: self.approval.clone(),
            path: match entry {
                None | Some(0) => Ok(self.approval.path.clone()),
                Some(id) => tree_relative_path(&self.manifest, id, |item| {
                    (item.parent, item.name.as_str(), item.size.is_none())
                }),
            },
            entry,
            size,
            cursor: None,
        })
    }

    fn manifest(
        &self,
        _index: usize,
        count: u64,
    ) -> FileFuture<'_, Vec<crate::native_file_transfer::DragEntry>> {
        Box::pin(async move {
            if self.manifest.len() as u64 != count {
                return Err(FileError::InvalidFile);
            }
            Ok(self.manifest.clone())
        })
    }
}

/// NativeFiles owns the peer protocol and journal. All user-file opens and
/// seeks, including the per-entry tree reads, go through the approved Conn #4.
struct CompanionSendSource {
    approval: Arc<ApprovedCompanionShare>,
    entry: Option<u64>,
    path: Result<PathBuf, FileError>,
    size: u64,
    cursor: Option<(u64, FileDataReader)>,
}

impl FileSource for CompanionSendSource {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            let end = offset
                .checked_add(length as u64)
                .filter(|end| *end <= self.size)
                .ok_or(FileError::SourceFailed)?;
            let path = self.path.as_deref().map_err(|err| *err)?;
            let previous = self.cursor.take();
            let approval = &self.approval;
            let work = async {
                let mut reader = match previous {
                    Some((current, reader)) if current == offset => reader,
                    other => {
                        drop(other);
                        let (length, reader) = approval
                            .backend
                            .open_approved_send_stream(
                                &approval.share_id,
                                approval.entry,
                                self.entry,
                                path,
                                offset,
                            )
                            .await
                            .map_err(|error| {
                                if error.kind() == io::ErrorKind::NotConnected {
                                    FileError::Interrupted
                                } else {
                                    FileError::SourceFailed
                                }
                            })?;
                        if length != self.size {
                            return Err(FileError::IntegrityMismatch);
                        }
                        reader
                    }
                };
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.map_err(|error| {
                    if error.kind() == io::ErrorKind::NotConnected {
                        FileError::Interrupted
                    } else {
                        FileError::SourceFailed
                    }
                })?;
                Ok((reader, bytes))
            };
            let (reader, bytes) = tokio::select! {
                biased;
                _ = approval.owner.cancelled() => return Err(FileError::Interrupted),
                result = work => result?,
            };
            if end < self.size {
                self.cursor = Some((end, reader));
            }
            Ok(bytes)
        })
    }
}

/// Service-lifetime intent, independent of the current node or console session.
#[derive(Default)]
struct DesktopHosts {
    desktop_apps_suspended_by_tray_exit: bool,
    pending_cleanup: Option<Arc<super::collab_bridge::NotificationLane>>,
    restored_stream: Weak<NativeClientRuntime>,
}

/// Production Session 0 node controller backing `UserBridgeHub`.
///
/// Shares the single `NativeClient` owned by Session 0, allows initial
/// onboarding (`CreateTeam` / `JoinTeam` / `StartPairing`) when the service
/// started before a node was initialized, persists host auto-mute into
/// `data_dir`, and propagates live host toggles to `AgentBridgeHub`.
pub struct ServiceNodeHost {
    self_ref: Weak<Self>,
    data_dir: PathBuf,
    agent_hub: Arc<AgentBridgeHub>,
    leases: LeaseRegistry,
    collab_hub: Arc<CollabHub>,
    clipboard: Arc<ServiceClipboardBridge>,
    file_data: Arc<ServiceFileDataHub>,
    shutdown: CancellationToken,
    /// Synchronous state lock — NEVER held across `.await` points so snapshot
    /// reads, `CancelPairing`, and `shutdown()` can never be blocked by
    /// in-flight network/onboarding futures.
    state: Mutex<ServiceNodeState>,
    /// Notified whenever an in-flight onboarding/pairing transition finishes.
    onboarding_done: Notify,
    /// Fast non-blocking pointer to the active `NativeClient` for priority
    /// `ForceReleaseDesktopInput` and viewer session open without touching
    /// onboarding state.
    active_client: Mutex<Option<Arc<NativeClient>>>,
    /// Serializes installation and remembers the runtime whose stream host was restored.
    desktop_hosts: tokio::sync::Mutex<DesktopHosts>,
    /// One 64 MiB Argon2 job across all companion connections, including jobs
    /// still running after their initiating connection has disconnected.
    recovery_export_permits: Arc<Semaphore>,
    /// Exact 128-bit export origin issued by an Admin `ExportRecoveryCard` call
    /// on the current active client so the interactive companion can commit
    /// `MarkRecoveryExported` after writing the file without a second UAC prompt.
    issued_recovery_export_origin: Mutex<Option<RecoveryExportOrigin>>,
}

impl ServiceNodeHost {
    pub fn new(
        data_dir: PathBuf,
        agent_hub: Arc<AgentBridgeHub>,
        leases: LeaseRegistry,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        Self::with_companion_hubs(
            data_dir,
            agent_hub,
            leases,
            shutdown,
            Arc::new(CollabHub::new()),
            Arc::new(ServiceFileDataHub::new()),
        )
    }

    fn with_companion_hubs(
        data_dir: PathBuf,
        agent_hub: Arc<AgentBridgeHub>,
        leases: LeaseRegistry,
        shutdown: CancellationToken,
        collab_hub: Arc<CollabHub>,
        file_data: Arc<ServiceFileDataHub>,
    ) -> Arc<Self> {
        let host = Arc::new_cyclic(|host| Self {
            self_ref: host.clone(),
            data_dir,
            agent_hub,
            leases,
            collab_hub,
            clipboard: Arc::new(ServiceClipboardBridge {
                node_host: host.clone(),
                host: Mutex::new(Weak::new()),
                toggle: tokio::sync::Mutex::new(()),
            }),
            file_data,
            shutdown,
            state: Mutex::new(ServiceNodeState {
                client: None,
                pairing: None,
                pairing_transition: false,
                onboarding_busy: false,
                onboarding_cancel: None,
                shutting_down: false,
                invitation: None,
                lease: None,
                suspension_task: None,
                throughput_tasks: tokio::task::JoinSet::new(),
                throughput_runs: HashMap::new(),
                last_error: None,
                opening_existing: false,
                suspended: false,
                node_work: None,
            }),
            onboarding_done: Notify::new(),
            active_client: Mutex::new(None),
            desktop_hosts: Default::default(),
            recovery_export_permits: Arc::new(Semaphore::new(1)),
            issued_recovery_export_origin: Mutex::new(None),
        });
        host.collab_hub.register_handler(host.clipboard.clone());
        host.collab_hub
            .register_handler(Arc::new(NotificationService::new(Arc::downgrade(&host))));
        host
    }

    /// Publishes an already-opened client with companion storage attached.
    pub async fn set_external_client(&self, client: Option<Arc<NativeClient>>) {
        let installed = client.clone();
        let old_work = {
            let _transition = match &installed {
                Some(client) => Some(client.migration.transition.lock().await),
                None => None,
            };
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if client.is_some()
                && (state.shutting_down
                    || state.onboarding_busy
                    || state.pairing.is_some()
                    || state.client.is_some())
            {
                return;
            }
            let old_work = state.node_work.take();
            if let Some(work) = &old_work {
                work.cancel.cancel();
            }
            if let Some(client) = &client {
                client.attach_companion(
                    self.file_data.into_native_file_transfer_backend(),
                    self.clipboard_capability_probe(),
                );
                self.file_data.set_node_client(client);
                state.node_work = Some(ServiceNodeWork::start(client, self, None).0);
                state.last_error = None;
                state.opening_existing = false;
                state.suspended = false;
            }
            state.client = client.clone();
            *self.active_client.lock().unwrap_or_else(|e| e.into_inner()) = client;
            old_work
        };
        if let Some(work) = old_work {
            work.stop().await;
        }
        if let Some(client) = installed {
            self.ensure_desktop_hosts(&client).await;
        }
    }

    fn clipboard_capability_probe(&self) -> ClipboardCapabilityProbe {
        let hub = Arc::clone(&self.collab_hub);
        Arc::new(move || companion_capability(hub.clipboard_ready()))
    }

    fn host_capabilities(&self) -> NativeHostCapabilities {
        NativeHostCapabilities {
            file_storage: Some(self.file_data.into_native_file_transfer_backend()),
            clipboard_probe: Some(self.clipboard_capability_probe()),
            windows_service: true,
        }
    }

    #[cfg(windows)]
    pub(crate) fn set_unattended_open_pending(&self, pending: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.opening_existing = pending;
    }

    /// Records or clears a Session 0 unattended startup error (e.g. `HostLease`
    /// contention or transient `NativeClient::open` failure) so companion UI
    /// snapshots surface it while background retries are in progress.
    pub fn set_startup_error(&self, error: Option<String>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.client.is_none() {
            state.last_error = error;
        }
    }

    /// Cancels any in-flight onboarding/pairing operations and releases all
    /// locally-owned `NativeClient` / `NativePairing` references on graceful
    /// service shutdown without waiting behind a cross-`.await` mutex.
    pub async fn shutdown(&self) {
        let (
            mut suspension_task,
            mut throughput_tasks,
            mut pairing,
            mut client,
            mut lease,
            node_work,
            wait_onboarding,
        ) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutting_down = true;
            let node_work = state.node_work.take();
            if let Some(work) = &node_work {
                work.cancel.cancel();
            }
            *self.active_client.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if let Some(cancel) = state.onboarding_cancel.take() {
                cancel.cancel();
            }
            (
                state.suspension_task.take(),
                std::mem::take(&mut state.throughput_tasks),
                state.pairing.take(),
                state.client.take(),
                state.lease.take(),
                node_work,
                state.onboarding_busy,
            )
        };

        if wait_onboarding {
            let wait_fut = async {
                loop {
                    let notified = self.onboarding_done.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let busy = self
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .onboarding_busy;
                    if !busy {
                        break;
                    }
                    notified.await;
                }
            };
            if tokio::time::timeout(SERVICE_SHUTDOWN_TIMEOUT, wait_fut)
                .await
                .is_err()
            {
                warn!(
                    "ServiceNodeHost::shutdown timed out waiting for cancelled onboarding task to exit"
                );
            }
            let extra_tasks = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if suspension_task.is_none() {
                    suspension_task = state.suspension_task.take();
                }
                if pairing.is_none() {
                    pairing = state.pairing.take();
                }
                if client.is_none() {
                    client = state.client.take();
                }
                if lease.is_none() {
                    lease = state.lease.take();
                }
                std::mem::take(&mut state.throughput_tasks)
            };
            let mut extra_tasks = extra_tasks;
            extra_tasks.abort_all();
            let _ = tokio::time::timeout(Duration::from_millis(250), async {
                while extra_tasks.join_next().await.is_some() {}
            })
            .await;
        }

        if let Some(task) = suspension_task.take() {
            task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }
        throughput_tasks.abort_all();
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            while throughput_tasks.join_next().await.is_some() {}
        })
        .await;
        if let Some(pairing) = pairing.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), pairing.close()).await;
        }
        if let Some(work) = node_work {
            work.stop().await;
        }
        // Any in-progress desktop installation must finish before retirement.
        drop(self.desktop_hosts.lock().await);
        if let Some(client) = client.take() {
            match Arc::try_unwrap(client) {
                Ok(owned) => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), owned.close()).await;
                }
                #[cfg(windows)]
                Err(shared) => {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), local_api::retire(&shared))
                            .await;
                }
                #[cfg(not(windows))]
                Err(_) => {}
            }
        }
        self.agent_hub.clear_on_agent_disconnect();
        drop(lease);
    }

    pub fn active_client(&self) -> Option<Arc<NativeClient>> {
        self.active_client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn has_issued_recovery_export_origin(&self, origin: RecoveryExportOrigin) -> bool {
        *self
            .issued_recovery_export_origin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            == Some(origin)
    }

    async fn record_recovery_delivery(
        &self,
        client: &Arc<NativeClient>,
        origin: RecoveryExportOrigin,
    ) -> Result<(), ClientError> {
        let _transition = client.migration.transition.lock().await;
        let runtime = client.runtime();
        let node = runtime.node.lock().await;
        // Pin the published client through the synchronous commit. Migration
        // and service detach/reopen must both serialize with this check.
        let active = self.active_client.lock().unwrap_or_else(|e| e.into_inner());
        if !active.as_ref().is_some_and(|c| Arc::ptr_eq(c, client)) {
            return Err(RecoverySaveConflict::StaleOrigin.into());
        }
        let outcome = runtime.record_recovery_file_delivery(&node, origin);
        if outcome.is_ok() {
            let mut issued = self
                .issued_recovery_export_origin
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *issued == Some(origin) {
                *issued = None;
            }
        }
        outcome
    }

    fn begin_onboarding_op(
        &self,
        conn_cancel: &CancellationToken,
        operation: OnboardingKind,
    ) -> Result<
        (
            OnboardingOpGuard<'_>,
            CancellationToken,
            PathBuf,
            Option<NativePairing>,
        ),
        InitializationFailure,
    > {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutting_down || self.shutdown.is_cancelled() {
            return Err(InitializationFailure::Conflict("服务正在停止".to_owned()));
        }
        if conn_cancel.is_cancelled() {
            return Err(InitializationFailure::Conflict(
                "会话已断开，已取消未提交操作".to_owned(),
            ));
        }
        if state.client.is_some() {
            return Err(InitializationFailure::Conflict("节点已存在".to_owned()));
        }
        if state.suspended {
            return Err(InitializationFailure::Conflict(
                "节点已存在，请先恢复运行".to_owned(),
            ));
        }
        if state.opening_existing {
            return Err(InitializationFailure::Conflict(
                "服务正在打开已有节点，请稍后重试".to_owned(),
            ));
        }
        if state.onboarding_busy {
            return Err(InitializationFailure::Conflict(
                "另一个入网或建网操作正在进行中".to_owned(),
            ));
        }
        if state.pairing.is_some() && operation != OnboardingKind::ReplacePairing {
            return Err(InitializationFailure::Conflict("正在配对".to_owned()));
        }
        let node_dir =
            match resolve_node_directory(&self.data_dir).map_err(InitializationFailure::Inspect)? {
                NodeDirectory::Fresh { node_dir } => node_dir,
                NodeDirectory::Existing { node_dir } => {
                    return Err(InitializationFailure::Existing(node_dir));
                }
            };
        if let Some(held) = &state.lease {
            // HostLease canonicalizes the parent even when its target is absent.
            let parent = self
                .data_dir
                .canonicalize()
                .map_err(InitializationFailure::Inspect)?;
            let requested = parent.join(node_dir.file_name().expect("fresh node has a name"));
            if held.directory() != requested {
                return Err(InitializationFailure::Conflict(
                    "节点目录与服务持有的锁不一致，请检查已有节点状态".to_owned(),
                ));
            }
        } else {
            let lease = HostLease::acquire(&node_dir)
                .map_err(|err| InitializationFailure::Conflict(err.to_string()))?;
            state.lease = Some(Arc::new(lease));
        }
        let dir = state
            .lease
            .as_ref()
            .expect("onboarding owns its node lease")
            .directory()
            .to_owned();
        let prev_pairing = state.pairing.take();
        let op_cancel = self.shutdown.child_token();
        state.onboarding_busy = true;
        state.onboarding_cancel = Some(op_cancel.clone());
        state.pairing_transition = operation == OnboardingKind::StartPairing;
        Ok((
            OnboardingOpGuard::new(self, state.lease.clone()),
            op_cancel,
            dir,
            prev_pairing,
        ))
    }

    /// Once the SDK starts staging a node, let it finish and settle SQLite
    /// even if the initiating control RPC is disconnected or aborted.
    async fn run_onboarding_worker<T, F>(
        &self,
        caller: &CancellationToken,
        run: impl FnOnce(Arc<Self>, CancellationToken) -> F + Send + 'static,
    ) -> Result<T, tokio::task::JoinError>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let host = self.self_ref.upgrade().expect("live service node host");
        let caller = caller.child_token();
        let _cancel_on_drop = caller.clone().drop_guard();
        tokio::spawn(run(host, caller)).await
    }

    async fn release_removed_node_if_present(&self) -> Result<(), InitializationFailure> {
        struct BusyResetGuard<'a>(&'a ServiceNodeHost);
        impl Drop for BusyResetGuard<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                state.onboarding_busy = false;
                self.0.onboarding_done.notify_waiters();
            }
        }

        let existing_client = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutting_down || state.onboarding_busy || state.opening_existing {
                return Ok(());
            }
            state.onboarding_busy = true;
            state.client.clone()
        };
        let _busy_guard = BusyResetGuard(self);

        let is_removed = if let Some(client) = &existing_client {
            client
                .membership_view(ViewScope::Host)
                .await
                .is_ok_and(|snapshot| {
                    snapshot.view.stage == miocube_core::membership_view::MembershipStage::Removed
                })
        } else {
            // Check offline disk state (e.g. service restarted after `leave`).
            match resolve_node_directory(&self.data_dir) {
                Ok(NodeDirectory::Existing { node_dir }) => {
                    NativeClient::inspect_saved_stage(&node_dir)
                        .await
                        .is_ok_and(|stage| {
                            stage == miocube_core::membership_view::MembershipStage::Removed
                        })
                }
                _ => false,
            }
        };
        if !is_removed {
            return Ok(());
        }
        let (suspension_task, mut throughput_tasks, taken_client, taken_lease, node_work) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutting_down || state.opening_existing {
                return Ok(());
            }
            let node_work = state.node_work.take();
            if let Some(work) = &node_work {
                work.cancel.cancel();
            }
            *self.active_client.lock().unwrap_or_else(|e| e.into_inner()) = None;
            state.invitation = None;
            state.suspended = false;
            (
                state.suspension_task.take(),
                std::mem::take(&mut state.throughput_tasks),
                state.client.take(),
                state.lease.take(),
                node_work,
            )
        };
        if let Some(task) = suspension_task {
            task.abort();
        }
        throughput_tasks.abort_all();
        if let Some(work) = node_work {
            work.cancel.cancel();
        }
        if let Some(retired) = taken_client {
            if let Err(error) = local_api::retire(&retired).await {
                warn!(%error, "could not fully retire removed node before re-onboarding");
            }
            drop(retired);
        }
        let old_dir = taken_lease.as_ref().map(|lease| lease.directory().to_owned());
        drop(taken_lease);
        let dir_to_archive = match old_dir {
            Some(dir) => Some(dir),
            None => match resolve_node_directory(&self.data_dir) {
                Ok(NodeDirectory::Existing { node_dir }) => Some(node_dir),
                _ => None,
            },
        };
        if let Some(old_node_dir) = dir_to_archive {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let nonce: u32 = rand::random();
            let archive_dir = self
                .data_dir
                .join(format!("node-removed-{stamp}-{nonce:08x}"));
            if old_node_dir != self.data_dir {
                if old_node_dir.exists()
                    && let Err(error) = std::fs::rename(&old_node_dir, &archive_dir)
                {
                    return Err(InitializationFailure::Inspect(error));
                }
            } else {
                // Flat legacy node directory: move ONLY node-identity marker files into
                // archive_dir so host config (`service-config.json` / operator_sid),
                // `file-staging`, `received/` and NTFS ACLs remain untouched.
                std::fs::create_dir_all(&archive_dir).map_err(InitializationFailure::Inspect)?;
                for entry in
                    std::fs::read_dir(&old_node_dir).map_err(InitializationFailure::Inspect)?
                {
                    let entry = entry.map_err(InitializationFailure::Inspect)?;
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if !local_api::is_node_marker_name(&name_str) {
                        continue;
                    }
                    if let Err(error) = std::fs::rename(entry.path(), archive_dir.join(&name))
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(InitializationFailure::Inspect(error));
                    }
                }
            }
        }
        Ok(())
    }

    async fn initialize_client(
        &self,
        caller: &CancellationToken,
        initialize: ServiceInitialization,
        replace_pairing: bool,
    ) -> Result<Option<InitialAdmission>, InitializationFailure> {
        self.run_onboarding_worker(caller, move |host, caller| async move {
            if caller.is_cancelled() || host.shutdown.is_cancelled() {
                return Err(InitializationFailure::Cancelled);
            }
            host.release_removed_node_if_present().await?;
            let kind = if replace_pairing {
                OnboardingKind::ReplacePairing
            } else {
                OnboardingKind::Initialize
            };
            let (_guard, cancel, dir, pairing) = host.begin_onboarding_op(&caller, kind)?;
            if let Some(pairing) = pairing
                && host
                    .stop_pairing(pairing)
                    .await
                    .map_err(InitializationFailure::Open)?
                    == PairingProfile::Saved
            {
                return Err(InitializationFailure::Existing(dir));
            }
            if dir.try_exists().map_err(InitializationFailure::Inspect)? {
                return Err(InitializationFailure::Conflict(
                    "节点已存在或正在配对".to_owned(),
                ));
            }
            if cancel.is_cancelled() || caller.is_cancelled() {
                return Err(InitializationFailure::Cancelled);
            }
            let invitation = initialize.invitation();
            let client = initialize
                .open(&dir, host.host_capabilities())
                .await
                .map_err(InitializationFailure::Open)?;
            host.install_new_client(client, &cancel, &caller, invitation, Some(&dir))
                .await
                .map_err(|_| InitializationFailure::Cancelled)
        })
        .await
        .map_err(|error| InitializationFailure::Open(error.into()))?
    }

    async fn install_new_client(
        &self,
        client: NativeClient,
        op_cancel: &CancellationToken,
        caller: &CancellationToken,
        invitation: Option<ClientInvitation>,
        uncommitted_dir: Option<&Path>,
    ) -> Result<Option<InitialAdmission>, String> {
        let client = Arc::new(client);

        let mut failure = "操作已取消".to_owned();
        let installed = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutting_down || op_cancel.is_cancelled() || caller.is_cancelled() {
                None
            } else if state.suspended
                && let Some(lease) = &state.lease
                && let Err(error) =
                    super::config::install_plan::release::set_node_paused(lease.directory(), false)
            {
                failure = error.to_string();
                None
            } else {
                self.file_data.set_node_client(&client);
                let disconnect_client = Arc::downgrade(&client);
                self.agent_hub.set_on_agent_disconnect(Arc::new(move || {
                    if let Some(client) = disconnect_client.upgrade() {
                        client.force_release_desktop_input();
                    }
                }));
                #[cfg(any(windows, test))]
                if state.suspension_task.is_none() {
                    let desktop_input = Arc::clone(&client.runtime().desktop_input);
                    state.suspension_task = Some(tokio::spawn(
                        super::agent_bridge::run_stream_suspension_coordinator(
                            self.leases.clone(),
                            desktop_input,
                            self.shutdown.child_token(),
                        ),
                    ));
                }
                *self.active_client.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Arc::clone(&client));
                state.client = Some(Arc::clone(&client));
                state.invitation = invitation.clone();
                let (work, initial_result) = ServiceNodeWork::start(&client, self, invitation);
                state.node_work = Some(work);
                state.last_error = None;
                state.opening_existing = false;
                state.suspended = false;
                Some(initial_result)
            }
        };

        let Some(initial_result) = installed else {
            if let Err(error) = local_api::retire(&client).await {
                warn!(%error, "could not fully retire uninstalled node");
            }
            drop(client);
            if let Some(dir) = uncommitted_dir
                && let Err(error) = tokio::fs::remove_dir_all(dir).await
                && error.kind() != io::ErrorKind::NotFound
            {
                warn!(
                    error_kind = ?error.kind(),
                    raw_os_error = ?error.raw_os_error(),
                    "could not remove cancelled node initialization directory"
                );
            }
            return Err(failure);
        };
        self.ensure_desktop_hosts(&client).await;
        if uncommitted_dir.is_some() {
            let auto_client = Arc::clone(&client);
            let receive_dir = self.data_dir.join("received");
            tokio::spawn(async move {
                // Poll briefly if the newly joined node is still awaiting approval.
                for _ in 0..30 {
                    let Ok(snapshot) = auto_client.local_service_snapshot(true, false).await else {
                        return;
                    };
                    if snapshot.access.member(snapshot.access.local) {
                        if snapshot
                            .state(crate::service_policy::Service::Files)
                            .is_some_and(|s| s.configured)
                        {
                            return;
                        }
                        if tokio::fs::create_dir_all(&receive_dir).await.is_ok() {
                            let _ = auto_client.enable_files(&receive_dir).await;
                        }
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
        }
        Ok(initial_result)
    }

    pub(super) async fn ensure_desktop_hosts(&self, client: &Arc<NativeClient>) {
        let mut hosts = self.desktop_hosts.lock().await;
        if let Err(error) = self.reconcile_desktop_hosts(client, &mut hosts).await {
            warn!(%error, "could not reconcile desktop hosts");
        }
    }

    async fn set_tray_exit_suspension(
        &self,
        suspended: bool,
        connection: &CancellationToken,
    ) -> Result<(), ClientError> {
        let mut hosts = self.desktop_hosts.lock().await;
        if connection.is_cancelled() {
            return Err("伴随进程已断开连接".into());
        }
        hosts.desktop_apps_suspended_by_tray_exit = suspended;
        let cleanup = self.collab_hub.set_notifications_suspended(suspended);
        // A retry is still waiting for the owner that held the copies when
        // Stop was committed. Losing Conn #3 is not a successful retirement.
        if !suspended {
            hosts.pending_cleanup = None;
        } else if hosts.pending_cleanup.is_none() {
            hosts.pending_cleanup = cleanup;
        }
        if !suspended && let Some(client) = self.active_client() {
            client.notifications().restore_after_tray_exit();
        }
        if let Some(client) = self.active_client() {
            self.reconcile_desktop_hosts(&client, &mut hosts).await?;
        }
        if let Some(lane) = &hosts.pending_cleanup {
            lane.wait_cleared().await?;
            hosts.pending_cleanup = None;
        }
        Ok(())
    }

    async fn reconcile_desktop_hosts(
        &self,
        client: &Arc<NativeClient>,
        hosts: &mut DesktopHosts,
    ) -> Result<(), ClientError> {
        if !self
            .active_client()
            .is_some_and(|active| Arc::ptr_eq(&active, client))
        {
            return Ok(());
        }
        let runtime = client.runtime();
        if hosts.desktop_apps_suspended_by_tray_exit {
            client.notifications().suspend_for_tray_exit().await;
            runtime.desktop_input.set_suspended(true);
            runtime.desktop_stream.set_suspended(true).await?;
            return Ok(());
        }
        if !client.status().await.member_ready() {
            return Ok(());
        }
        runtime.desktop_input.set_suspended(false);
        runtime.desktop_stream.set_suspended(false).await?;
        #[cfg(windows)]
        if !client.desktop_input_status().capable {
            self.agent_hub.install_desktop_input(client).await;
        }
        let current = Arc::downgrade(&runtime);
        if Weak::ptr_eq(&hosts.restored_stream, &current) {
            return Ok(());
        }
        let stream = super::user_protocol::desktop_stream_host_status(
            &client.desktop_stream_status(),
            self.agent_hub.host_mute_enabled(),
        );
        if !(stream.enabled && stream.host_ready)
            && let Err(err) = client
                .restore_desktop_stream_host(self.agent_hub.desktop_stream_host())
                .await
        {
            warn!(%err, "failed to restore Desktop Stream host in the Windows Service");
            return Ok(());
        }
        hosts.restored_stream = current;
        Ok(())
    }

    async fn start_pairing(
        &self,
        alias: Option<String>,
        conn_cancel: &CancellationToken,
    ) -> Result<String, InitializationFailure> {
        let alias = parse_optional_alias(alias).map_err(InitializationFailure::Conflict)?;
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.shutting_down
                && !conn_cancel.is_cancelled()
                && state.client.is_none()
                && let Some(pairing) = &state.pairing
            {
                return pairing
                    .information_snapshot()
                    .and_then(|info| info.text())
                    .map_err(|err| InitializationFailure::Open(err.into()));
            }
        }
        self.release_removed_node_if_present().await?;
        let (mut guard, op_cancel, dir, _) =
            self.begin_onboarding_op(conn_cancel, OnboardingKind::StartPairing)?;
        let started = tokio::select! {
            biased;
            _ = op_cancel.cancelled() => {
                return Err(InitializationFailure::Cancelled);
            }
            _ = conn_cancel.cancelled() => {
                return Err(InitializationFailure::Cancelled);
            }
            res = NativePairing::start_named(
                &dir,
                Ipv4Addr::UNSPECIFIED,
                Default::default(),
                alias,
            ) => res,
        };
        let pairing = started.map_err(InitializationFailure::Open)?;
        let code = match pairing.information_snapshot().and_then(|info| info.text()) {
            Ok(code) => code,
            Err(error) => {
                self.stop_pairing(pairing)
                    .await
                    .map_err(InitializationFailure::Open)?;
                return Err(InitializationFailure::Open(error.into()));
            }
        };
        let completion = pairing.completion();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.shutting_down && !op_cancel.is_cancelled() && !conn_cancel.is_cancelled() {
                state.pairing = Some(pairing);
                state.last_error = None;
                // Publish and release together: an immediate receipt or cancel
                // must never see a live listener owned by a busy start.
                guard.release(&mut state);
                let host = self.self_ref.clone();
                tokio::spawn(async move {
                    if let Some(receipt) = completion.await
                        && let Some(host) = host.upgrade()
                    {
                        host.finish_pairing(receipt).await;
                    }
                });
                return Ok(code);
            }
        }
        self.stop_pairing(pairing)
            .await
            .map_err(InitializationFailure::Open)?;
        Err(InitializationFailure::Cancelled)
    }

    /// The caller owns onboarding_busy and the lease through this commit.
    async fn stop_pairing(&self, pairing: NativePairing) -> Result<PairingProfile, ClientError> {
        let result = pairing.close().await.and_then(|profile| {
            if matches!(profile, PairingProfile::Saved)
                && let Some(lease) = &self.state.lock().unwrap().lease
            {
                super::config::install_plan::release::set_node_paused(lease.directory(), true)?;
            }
            Ok(profile)
        });
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.suspended = !matches!(result, Ok(PairingProfile::Fresh));
        state.last_error = result.as_ref().err().map(ToString::to_string);
        result
    }

    async fn cancel_pairing(&self, caller: &CancellationToken) -> Result<(), ClientError> {
        let done = self.onboarding_done.notified();
        tokio::pin!(done);
        let work = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if caller.is_cancelled() || state.shutting_down {
                return Err("会话已断开，已取消未提交操作".into());
            }
            if state.pairing_transition {
                // Wait only for this operation. Never retry cancellation
                // against whatever session may have replaced it.
                done.as_mut().enable();
                if let Some(cancel) = &state.onboarding_cancel {
                    cancel.cancel();
                }
                None
            } else if let Some(pairing) = state.pairing.take() {
                state.onboarding_busy = true;
                state.pairing_transition = true;
                let lease = state.lease.clone();
                let host = self.self_ref.upgrade().expect("live service node host");
                Some(tokio::spawn(async move {
                    let _guard = OnboardingOpGuard::new(&host, lease);
                    host.stop_pairing(pairing).await
                }))
            } else {
                return Ok(());
            }
        };
        if let Some(work) = work {
            work.await??;
        } else {
            done.await;
        }
        Ok(())
    }

    async fn finish_pairing(&self, receipt: PairingReceipt) {
        let (pairing, op_cancel, _guard) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutting_down || self.shutdown.is_cancelled() || state.onboarding_busy {
                return;
            }
            let Some(pairing) = state.pairing.take_if(|pairing| receipt.matches(pairing)) else {
                return;
            };
            let op_cancel = self.shutdown.child_token();
            state.onboarding_busy = true;
            state.pairing_transition = true;
            state.onboarding_cancel = Some(op_cancel.clone());
            // Only successful installation clears suspension, including
            // when cancellation races open.
            state.suspended = true;
            (
                pairing,
                op_cancel,
                OnboardingOpGuard::new(self, state.lease.clone()),
            )
        };
        match pairing
            .activate(Ipv4Addr::UNSPECIFIED, self.host_capabilities())
            .await
        {
            Ok((client, invitation)) => {
                let error = match self
                    .install_new_client(client, &op_cancel, &self.shutdown, Some(invitation), None)
                    .await
                {
                    Ok(Some(initial_result)) => tokio::select! {
                        biased;
                        _ = op_cancel.cancelled() => None,
                        result = initial_result => result.ok().and_then(Result::err),
                    },
                    Ok(None) => unreachable!("a pairing supplies an invitation"),
                    Err(error) => Some(error),
                };
                if let Some(error) = error {
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_error = Some(error);
                }
            }
            Err(err) => {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_error = Some(err.to_string());
            }
        }
    }

    async fn build_ui_snapshot(
        &self,
        mut runtime: ServiceRuntimeSnapshot,
    ) -> Result<(ServiceUiSnapshot, Option<u64>), ClientError> {
        let (
            client,
            samples,
            file_rows,
            pairing_active,
            pairing_code,
            last_error,
            opening_existing,
            suspended,
        ) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let client = self.active_client();
            runtime.run_id = guard.node_work.as_ref().map(|work| work.run_id);
            let starting = guard.opening_existing || (client.is_none() && guard.onboarding_busy);
            let code = if runtime.caller_access_tier == Some(LocalApiAccessTier::Admin) {
                guard.current_pairing_text()
            } else {
                Ok(None)
            };
            let (code, last_error) = match code {
                Ok(code) => (code, guard.last_error.clone()),
                Err(err) => (None, Some(err.to_string())),
            };
            (
                client,
                guard.node_work.as_ref().map(|work| work.samples.clone()),
                guard
                    .node_work
                    .as_ref()
                    .map(|work| work.file_rows.clone())
                    .unwrap_or_default(),
                guard.pairing.is_some(),
                code,
                last_error,
                starting,
                guard.suspended,
            )
        };
        let Some(client) = client else {
            let stage = if opening_existing {
                ServiceNodeStage::Starting
            } else if pairing_active {
                ServiceNodeStage::Pairing
            } else if suspended {
                ServiceNodeStage::Paused
            } else {
                ServiceNodeStage::New
            };
            return Ok((
                ServiceUiSnapshot {
                    runtime,
                    stage,
                    pairing_code,
                    last_error,
                    ..Default::default()
                },
                None,
            ));
        };

        let snapshot = client.membership_view(ViewScope::Host).await?;
        let view = snapshot.view;
        let holds_genesis = snapshot.holds_genesis;
        let samples = samples.ok_or("node run retired")?;
        let (sample, links_raw) = samples.read(&client).await;
        let online_peers: std::collections::BTreeSet<String> = links_raw
            .peers
            .iter()
            .filter(|peer| peer.session.is_some())
            .map(|peer| peer.peer.to_string())
            .collect();

        let self_id = snapshot.node_id;
        let administrator = view.administrator;
        let stage = membership_stage(view.stage);
        let ready = view.stage.is_ready();

        let requests = view
            .pending_admissions
            .into_iter()
            .map(join_request_dto)
            .collect();

        let local_rule = |policy: &crate::service_policy::RuleStatus| {
            view.members
                .iter()
                .any(|peer| peer.current && peer.id == policy.provider)
        };
        let clipboard = {
            let policy = client
                .service_rule_status(Service::Clipboard)
                .await
                .ok()
                .filter(local_rule);
            let mut status = client.runtime().clipboard.status_with_capability().await;
            if !self.collab_hub.clipboard_ready() {
                status.enabled = false;
                status.capability = companion_capability(false);
            }
            let peers = view
                .members
                .iter()
                .filter(|peer| {
                    !peer.current
                        && policy
                            .as_ref()
                            .is_some_and(|p| p.rule.allows_member(peer.id))
                })
                .map(|peer| miocube_types::VerifyingKeyId::from_bytes(*peer.id.as_bytes()));
            Some(ServiceClipboardSnapshot::new(
                super::user_protocol::clipboard_status_dto(status),
                peers,
            ))
        };
        let files = if ready {
            let targets = client
                .file_targets()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|id| id.to_string())
                .collect();
            let receiving = client.files_enabled();
            let allowed_peers = client
                .service_rule_status(Service::Files)
                .await
                .ok()
                .filter(local_rule)
                .map(|policy| {
                    view.members
                        .iter()
                        .filter(|peer| !peer.current && policy.rule.allows_member(peer.id))
                        .map(|peer| peer.id.to_string())
                        .collect()
                })
                .unwrap_or_default();
            let (shares, tasks) = file_rows.project(&client.runtime());
            let receive_folder = Some(
                self.file_data
                    .receive_folder()
                    .map_err(|err| err.to_string())
                    .and_then(|folder| {
                        folder.ok_or_else(|| "交互式伴随进程尚未选择文件接收目录。".to_owned())
                    }),
            );
            Some(ServiceFilesSnapshot {
                targets,
                allowed_peers,
                receiving,
                shares,
                tasks,
                receive_folder,
            })
        } else {
            None
        };

        let devices = view
            .members
            .into_iter()
            .map(|member| {
                let id = member.id.to_string();
                ServiceDeviceDto {
                    online: member.current || online_peers.contains(&id),
                    role: member_role(&member),
                    id,
                    name: member.display_name,
                    current: member.current,
                }
            })
            .collect();

        let desktop_input = Some(DesktopInputStatusDto::from(&client.desktop_input_status()));
        let desktop_stream = Some(super::user_protocol::desktop_stream_host_status(
            &client.desktop_stream_status(),
            self.agent_hub.host_mute_enabled(),
        ));

        if ready {
            runtime.features = Some(
                host_features::read_host_features(
                    &client,
                    self.collab_hub.clipboard_ready(),
                    cfg!(windows),
                )
                .await,
            );
        }
        if self.run_id() != runtime.run_id {
            return Err("node restarted during snapshot".into());
        }
        Ok((
            ServiceUiSnapshot {
                runtime,
                stage,
                node_id: Some(self_id.to_string()),
                network_anchor: Some(snapshot.anchor.into()),
                display_name: snapshot.display_name,
                has_device_alias: snapshot.has_device_alias,
                administrator,
                holds_genesis,
                pairing_code: None,
                devices,
                requests,
                links: Some(MemberLinksDto::from(&links_raw)),
                files,
                desktop_input,
                desktop_stream,
                clipboard,
                notifications: client.notification_status(),
                last_error,
            },
            Some(sample),
        ))
    }

    async fn set_notifications_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let client = self.require_client()?;
        if enabled {
            client.enable_notifications().await
        } else {
            client.disable_notifications().await
        }
    }

    async fn set_clipboard_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let _toggle = self.clipboard.toggle.lock().await;
        if !enabled {
            return self.require_client()?.disable_clipboard().await;
        }
        let attachment = self
            .collab_hub
            .active()
            .filter(|_| self.collab_hub.clipboard_ready())
            .ok_or(SERVICE_CLIPBOARD_UNAVAILABLE)?;
        let client = self.require_client()?;
        let runtime = client.runtime();
        if runtime.clipboard.status().enabled {
            return Ok(());
        }
        let (render_tx, renders) = mpsc::channel(16);
        let wake = Arc::new(Notify::new());
        let (host, snapshots) = ServiceClipboardHost::new(
            self.collab_hub.clone(),
            render_tx,
            // Only attachment/eligibility changes signal refresh; renders use render_tx.
            wake.clone(),
            runtime.clipboard.render_outcome_callback(),
        );
        {
            // Serialize installation and the new generation's on_attach callback.
            let mut slot = self.clipboard.host.lock().unwrap();
            let current = self
                .collab_hub
                .active()
                .filter(|a| {
                    a.bridge_id == attachment.bridge_id && self.collab_hub.clipboard_ready()
                })
                .ok_or(SERVICE_CLIPBOARD_UNAVAILABLE)?;
            host.on_attach(&current);
            *slot = Arc::downgrade(&host);
        }
        if !host.is_available() {
            return Err(SERVICE_CLIPBOARD_UNAVAILABLE.into());
        }
        client
            .enable_clipboard_with_host(host, snapshots, renders, wake)
            .await?;
        Ok(())
    }

    async fn set_local_service_access(
        &self,
        service: Service,
        peer: &str,
        allowed: bool,
    ) -> Result<(), ClientError> {
        self.require_client()?
            .set_local_service_peer_rule(service, peer.parse()?, allowed)
            .await
    }

    fn run_id(&self) -> Option<NodeRunId> {
        self.state
            .lock()
            .unwrap()
            .node_work
            .as_ref()
            .map(|work| work.run_id)
    }

    async fn precodes(&self, query: miocube_types::host_ipc::PrecodeQuery) -> UserControlResponse {
        let (client, run_id) = {
            let state = self.state.lock().unwrap();
            let (Some(client), Some(work)) = (&state.client, &state.node_work) else {
                return local_api::error(LocalApiErrorCode::NotRunning, "the node is not running")
                    .into();
            };
            (client.clone(), work.run_id)
        };
        let page = host_features::list_precodes(&client, run_id, query).await;
        if self.run_id() != Some(run_id) {
            return local_api::error(
                LocalApiErrorCode::Conflict,
                "node restarted; refresh precodes",
            )
            .into();
        }
        match page {
            Ok(page) => UserControlResponse::Precodes { page },
            Err(error) => error.into(),
        }
    }

    fn require_client(&self) -> Result<Arc<NativeClient>, ClientError> {
        self.active_client().ok_or_else(|| "节点尚未打开".into())
    }

    fn require_file_data(&self) -> Result<(), IpcError> {
        if self.file_data.is_attached() {
            Ok(())
        } else {
            Err(IpcError::NoInteractiveCompanion)
        }
    }

    async fn set_files_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        if enabled {
            self.require_file_data()?;
            let client = self.require_client()?;
            if !client.runtime().files.configured_enabled() {
                let (folder, directory) = self
                    .file_data
                    .receive_folder()?
                    .ok_or("the interactive companion has no receive directory configured")?;
                // This path is metadata. NativeFiles delegates the receive
                // directory check and all storage to its installed backend.
                let result = match folder {
                    #[cfg(windows)]
                    FileReceiveFolderDto::SystemDownloads => client.enable_downloads_files().await,
                    _ => client.enable_files(directory).await,
                };
                if result.is_err() {
                    self.require_file_data()?;
                }
                result?;
            }
            Ok(())
        } else {
            self.require_client()?.disable_files().await
        }
    }

    fn decide_file(&self, task: &str, approve: bool) -> Result<bool, ClientError> {
        if approve {
            self.require_file_data()?;
            self.require_client()?.approve_file(task)
        } else {
            self.require_client()?.reject_file(task)
        }
    }

    fn cancel_file(&self, task: &str) -> Result<bool, ClientError> {
        // NativeFiles owns the cancellation state and asks its backend to
        // discard inbound bytes after the receive worker has stopped.
        self.require_client()?.cancel_file(task)
    }

    async fn cleanup_file_partial(&self, task: &str) -> Result<(), ClientError> {
        let result = self.require_client()?.clear_file_partial(task).await;
        if result.is_err() {
            self.require_file_data()?;
        }
        result
    }

    async fn submit_companion_share(
        &self,
        peer: &str,
        paths: Vec<PathBuf>,
        owner: &CancellationToken,
    ) -> Result<(), ClientError> {
        let endpoint = peer.parse()?;
        let client = self.require_client()?;
        if !client.file_targets().await?.contains(&endpoint) {
            return Err("该设备当前不可接收文件。".into());
        }
        if owner.is_cancelled() {
            return Err(IpcError::NoInteractiveCompanion.into());
        }
        let approvals = self.approve_companion_share(peer, paths, owner).await?;
        let mut files = Vec::with_capacity(approvals.len());
        for approval in approvals {
            // Every index already has an owner. Early return drops the tail
            // into Conn #4's bounded return queue, including undescribed roots.
            if owner.is_cancelled() {
                return Err(IpcError::NoInteractiveCompanion.into());
            }
            let (file, source) = CompanionShareSource::describe(approval).await?;
            files.push((
                file,
                source as Arc<dyn crate::native_file_transfer::DragSource>,
            ));
        }
        if owner.is_cancelled() {
            return Err(IpcError::NoInteractiveCompanion.into());
        }
        // All approvals cross the admission boundary together. Only the share
        // scheduler may turn a queued item into an active transfer.
        client.start_companion_share(endpoint, files).await?;
        Ok(())
    }

    async fn approve_companion_share(
        &self,
        peer: &str,
        paths: Vec<PathBuf>,
        owner: &CancellationToken,
    ) -> Result<Vec<Arc<ApprovedCompanionShare>>, IpcError> {
        let share_id = self.file_data.submit_share(peer, paths.clone()).await?;
        let backend = self.file_data.into_native_file_transfer_backend();
        Ok(paths
            .into_iter()
            .enumerate()
            .map(|(entry, path)| {
                Arc::new(ApprovedCompanionShare {
                    hub: self.file_data.clone(),
                    backend: backend.clone(),
                    share_id: share_id.clone(),
                    entry: entry as u32,
                    path,
                    owner: owner.clone(),
                })
            })
            .collect())
    }

    async fn resume_companion_send(
        &self,
        task: &str,
        replacement: Option<PathBuf>,
        owner: Option<&CancellationToken>,
    ) -> Result<(), ClientError> {
        let client = self.require_client()?;
        let Some(path) = replacement else {
            // Receipt reconciliation does not need the companion or a source.
            return client.continue_file(task).await;
        };
        let owner = owner
            .filter(|owner| !owner.is_cancelled())
            .ok_or(IpcError::NoInteractiveCompanion)?;
        let status = client
            .runtime()
            .files
            .tasks
            .status_for(task)
            .ok_or(FileError::UnknownTask)?;
        if status.error == Some(FileError::RestartRequired) {
            return Err(FileError::RestartRequired.into());
        }
        if status.direction != "send"
            || !matches!(
                status.state,
                FileState::Paused | FileState::ResultUnconfirmed
            )
        {
            return Err(FileError::Busy.into());
        }
        let mut approvals = self
            .approve_companion_share(&status.peer, vec![path], owner)
            .await?;
        let (descriptor, source) =
            CompanionShareSource::describe(approvals.pop().expect("one approved entry")).await?;
        client
            .continue_companion_share(task, descriptor, source)
            .await
    }

    async fn remote_provider_policies(&self) -> Result<UserControlResponse, ClientError> {
        let client = self.require_client()?;
        let access = service_access(&client).await?;
        let mut policies = Vec::new();
        for policy in access.ledger.policies() {
            if policy.provider != access.local && access.member(policy.provider) {
                policies.push(RemoteProviderPolicyDto {
                    provider: policy.provider.to_string(),
                    scope: service_scope(policy.service)?,
                    allowed: policy.rule.allows_member(access.local),
                });
            }
        }
        Ok(UserControlResponse::RemoteProviderPolicies { policies })
    }

    async fn set_desktop_input_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let client = self.require_client()?;
        client.set_desktop_input_enabled(enabled).await?;
        client.notify_service_sync();
        Ok(())
    }

    async fn set_desktop_stream_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let mut hosts = self.desktop_hosts.lock().await;
        let client = self.require_client()?;
        let host = enabled.then(|| self.agent_hub.desktop_stream_host() as _);
        client
            .set_desktop_stream_host_enabled(enabled, host)
            .await?;
        hosts.restored_stream = Arc::downgrade(&client.runtime());
        client.notify_service_sync();
        Ok(())
    }

    async fn set_desktop_input_access(&self, peer: &str, allowed: bool) -> Result<(), ClientError> {
        self.require_client()?
            .set_desktop_input_permission(peer.parse()?, allowed)
            .await
    }

    async fn set_desktop_stream_access(
        &self,
        peer: &str,
        allowed: bool,
    ) -> Result<(), ClientError> {
        let client = self.require_client()?;
        client
            .set_desktop_stream_member_allowed(peer.parse()?, allowed)
            .await?;
        client.notify_service_sync();
        Ok(())
    }

    async fn call_live_feature(&self, request: UserControlRequest) -> UserControlResponse {
        let Some(client) = self.active_client() else {
            return local_api::error(LocalApiErrorCode::NotRunning, "the node is not running")
                .into();
        };
        let node_dir = client.runtime().node.lock().await.directory.clone();
        host_features::call(client, &node_dir, request)
            .await
            .unwrap_or_else(Into::into)
    }

    async fn network_lifecycle(&self, resume: bool) -> UserControlResponse {
        #[cfg(windows)]
        {
            if !resume && matches!(self.node(), LocalApiHostNode::Inactive(ApiStage::Pairing)) {
                return local_api::error(ApiCode::Conflict, "finish or cancel pairing first")
                    .into();
            }
            let host = self.self_ref.upgrade().expect("live service node host");
            let request = if resume {
                ApiRequest::Up
            } else {
                ApiRequest::Down
            };
            match host.local_api_lifecycle(&request).await {
                Ok(ApiResponse::Ok) => UserControlResponse::Ok,
                Ok(_) => unreachable!("up and down only return Ok or a coded error"),
                Err(error) => error.into(),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = resume;
            local_api::error(
                LocalApiErrorCode::Unsupported,
                "service lifecycle is Windows-only",
            )
            .into()
        }
    }
}

#[cfg(windows)]
impl ServiceNodeHost {
    pub(crate) async fn try_open_unattended(
        &self,
    ) -> Result<bool, super::agent_bridge::UnattendedOpenError> {
        use super::agent_bridge::UnattendedOpenError;

        let NodeDirectory::Existing { node_dir: dir } = resolve_node_directory(&self.data_dir)
            .map_err(|error| UnattendedOpenError::InspectFailed(error.to_string()))?
        else {
            return Ok(false);
        };
        self.open_saved_node(dir, &self.shutdown, true, |_| {})
            .await
    }

    async fn open_saved_node(
        &self,
        dir: PathBuf,
        caller: &CancellationToken,
        unattended: bool,
        on_client_error: impl FnOnce(&ClientError) + Send,
    ) -> Result<bool, super::agent_bridge::UnattendedOpenError> {
        use super::agent_bridge::UnattendedOpenError;

        let open_failed = |detail: String| UnattendedOpenError::OpenFailed {
            node_dir: dir.clone(),
            detail,
        };
        let (op_cancel, lease, guard_lease) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.client.is_some() {
                return Ok(true);
            }
            if state.onboarding_busy || state.pairing.is_some() || state.shutting_down {
                return Err(open_failed(
                    "another node transition is in progress".to_owned(),
                ));
            }
            if let Some(held) = &state.lease
                && held.directory()
                    != dir
                        .canonicalize()
                        .map_err(|err| open_failed(err.to_string()))?
            {
                return Err(open_failed(
                    "saved state is outside the leased node directory".to_owned(),
                ));
            }
            let lease = if state.lease.is_none() {
                Some(
                    HostLease::acquire(&dir)
                        .map_err(|error| UnattendedOpenError::LeaseContention {
                            node_dir: dir.clone(),
                            detail: error.to_string(),
                        })
                        .map(Arc::new)?,
                )
            } else {
                None
            };
            let op_cancel = self.shutdown.child_token();
            state.onboarding_cancel = Some(op_cancel.clone());
            state.onboarding_busy = true;
            let guard_lease = lease
                .as_ref()
                .or(state.lease.as_ref())
                .expect("node lease was acquired")
                .clone();
            (op_cancel, lease, guard_lease)
        };
        let open_dir = guard_lease.directory().to_owned();
        let _operation = OnboardingOpGuard::new(self, Some(guard_lease));

        if unattended
            && super::config::install_plan::release::node_paused(&open_dir)
                .map_err(|error| UnattendedOpenError::InspectFailed(error.to_string()))?
        {
            let mut state = self.state.lock().unwrap();
            if lease.is_some() {
                state.lease = lease;
            }
            state.suspended = true;
            return Ok(false);
        }
        if op_cancel.is_cancelled() || caller.is_cancelled() {
            return Err(open_failed("node open cancelled".to_owned()));
        }
        let client = self
            .host_capabilities()
            .open(&open_dir, Ipv4Addr::UNSPECIFIED)
            .await
            .map_err(|error| {
                on_client_error(&error);
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.suspended {
                    state.last_error = Some(error.to_string());
                }
                open_failed(error.to_string())
            })?;
        if let Some(lease) = lease {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).lease = Some(lease);
        }
        self.install_new_client(client, &op_cancel, caller, None, None)
            .await
            .map_err(open_failed)?;
        Ok(true)
    }

    fn local_api_client_failure(
        &self,
        operation: &'static str,
        message: &'static str,
    ) -> impl FnOnce(ClientError) -> local_api::Failure + '_ {
        move |err| {
            super::scm::warn_local_api_failure(&self.data_dir, operation, err.as_ref());
            local_api::failed(message)(err)
        }
    }

    async fn local_api_lifecycle(self: &Arc<Self>, request: &ApiRequest) -> ApiResult {
        match request {
            ApiRequest::RecordRecoveryCardDelivery { origin } => {
                let client = self.active_client().ok_or_else(|| {
                    local_api::error(ApiCode::NotRunning, "the node is not running")
                })?;
                self.record_recovery_delivery(&client, *origin)
                    .await
                    .map_err(local_api::LocalApiError::recovery_save)?;
                Ok(ApiResponse::Ok)
            }
            ApiRequest::AcknowledgeRecoverySaved => {
                let client = self.active_client().ok_or_else(|| {
                    local_api::error(ApiCode::NotRunning, "the node is not running")
                })?;
                client
                    .acknowledge_recovery_saved()
                    .await
                    .map_err(local_api::LocalApiError::recovery_save)?;
                self.ensure_desktop_hosts(&client).await;
                Ok(ApiResponse::Ok)
            }
            ApiRequest::Up => {
                match self.node() {
                    LocalApiHostNode::Running(_) => return Ok(ApiResponse::Ok),
                    LocalApiHostNode::Inactive(ApiStage::Starting | ApiStage::Pairing) => {
                        return Err(local_api::error(
                            ApiCode::Busy,
                            "another node transition is in progress",
                        ));
                    }
                    LocalApiHostNode::Inactive(_) => {}
                }
                let NodeDirectory::Existing { node_dir: dir } =
                    resolve_node_directory(&self.data_dir).map_err(|err| {
                        local_api::failed("could not inspect the saved node")(err.into())
                    })?
                else {
                    return Err(local_api::error(
                        ApiCode::Unconfigured,
                        "initialize or join a node first",
                    ));
                };
                self.run_onboarding_worker(&self.shutdown, move |host, caller| async move {
                    host.open_saved_node(dir, &caller, false, |err| {
                        super::scm::warn_local_api_failure(&host.data_dir, "up", err.as_ref());
                    })
                    .await
                })
                .await
                .map_err(|_| local_api::error(ApiCode::Internal, "node open worker stopped"))?
                .map_err(|_| {
                    local_api::error(ApiCode::Internal, "could not reopen the saved node")
                })?;
                Ok(ApiResponse::Ok)
            }
            ApiRequest::Down => {
                // A CLI disconnect must not interrupt retirement after the
                // host takes its live client out of circulation.
                let host = self.clone();
                tokio::spawn(async move { host.suspend_node().await })
                    .await
                    .map_err(|_| local_api::error(ApiCode::Internal, "could not stop the node"))?
            }
            ApiRequest::Init { alias } | ApiRequest::Join { alias, .. } => {
                let parsed = LocalApiInitialization::parse(request)?;
                let alias = alias
                    .as_deref()
                    .map(DeviceAlias::new)
                    .transpose()
                    .map_err(|_| {
                        local_api::error(ApiCode::InvalidArgument, "invalid device alias")
                    })?;
                let initialize = match (parsed.invitation, request) {
                    (Some(invitation), _) => ServiceInitialization::Join(invitation, alias),
                    (None, ApiRequest::Join { credential, .. }) => ServiceInitialization::Guest(
                        GuestInvitation::decode(credential.as_str().trim().as_bytes()).map_err(
                            |_| {
                                local_api::error(
                                    ApiCode::InvalidArgument,
                                    "invalid guest invitation",
                                )
                            },
                        )?,
                    ),
                    _ => ServiceInitialization::Create(alias, None),
                };
                let operation = if matches!(request, ApiRequest::Init { .. }) {
                    "init"
                } else {
                    "join"
                };
                self.initialize_client(&self.shutdown, initialize, false)
                    .await
                    .map_err(|failure| {
                        failure.into_api_failure(
                            self.local_api_client_failure(
                                operation,
                                "could not initialize the node",
                            ),
                        )
                    })?;
                Ok(ApiResponse::Ok)
            }
            ApiRequest::PairStart { alias } => {
                let code = self
                    .start_pairing(alias.clone(), &self.shutdown)
                    .await
                    .map_err(|failure| {
                        failure.into_api_failure(local_api::failed("could not start pairing"))
                    })?;
                Ok(ApiResponse::PairingStarted {
                    pairing_text: code.into(),
                })
            }
            ApiRequest::PairCurrent => {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let code = state.current_pairing_text().map_err(|_| {
                    local_api::error(ApiCode::Internal, "could not encode pairing information")
                })?;
                Ok(ApiResponse::CurrentPairing {
                    pairing_text: code.map(Into::into),
                })
            }
            ApiRequest::PairCancel => {
                self.cancel_pairing(&self.shutdown).await.map_err(
                    self.local_api_client_failure("pair cancel", "could not stop pairing"),
                )?;
                Ok(ApiResponse::Ok)
            }
            ApiRequest::LeaveNetwork { confirm } => {
                let client = self.require_client().map_err(|_| {
                    local_api::error(ApiCode::NotRunning, "the node is not running")
                })?;
                // Leaving changes membership on this generation. The host
                // retains ownership so callers can observe Removed and reapply.
                local_api::leave_network(&client, *confirm).await
            }
            _ => unreachable!("only host lifecycle requests reach this hook"),
        }
    }

    async fn suspend_node(&self) -> ApiResult {
        let (client, pairing, suspension, mut throughput, node_work, _operation) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.onboarding_busy || state.opening_existing || state.shutting_down {
                return Err(local_api::error(
                    ApiCode::Busy,
                    "another node transition is in progress",
                ));
            }
            if state.suspended {
                return Ok(ApiResponse::Ok);
            }
            if state.client.is_none() && state.pairing.is_none() {
                return Err(local_api::error(
                    ApiCode::NotRunning,
                    "the node is not running",
                ));
            }
            if state.client.is_some() {
                let NodeDirectory::Existing { node_dir } = resolve_node_directory(&self.data_dir)
                    .map_err(|err| {
                    local_api::failed("could not inspect the node")(err.into())
                })?
                else {
                    return Err(local_api::error(ApiCode::Conflict, "missing saved node"));
                };
                super::config::install_plan::release::set_node_paused(&node_dir, true).map_err(
                    |err| local_api::failed("could not persist node suspension")(err.into()),
                )?;
            }
            state.onboarding_busy = true;
            state.pairing_transition = state.pairing.is_some();
            let node_work = state.node_work.take();
            if let Some(work) = &node_work {
                work.cancel.cancel();
            }
            *self.active_client.lock().unwrap_or_else(|e| e.into_inner()) = None;
            (
                state.client.clone(),
                state.pairing.take(),
                state.suspension_task.take(),
                std::mem::take(&mut state.throughput_tasks),
                node_work,
                OnboardingOpGuard::new(self, state.lease.clone()),
            )
        };
        if let Some(pairing) = pairing {
            self.stop_pairing(pairing).await.map_err(
                self.local_api_client_failure("down (close pairing)", "could not stop pairing"),
            )?;
            return Ok(ApiResponse::Ok);
        }
        let client = client.expect("a client or pairing was reserved");
        self.agent_hub.clear_on_agent_disconnect();
        throughput.shutdown().await;
        if let Some(task) = suspension {
            task.abort();
            let _ = task.await;
        }
        if let Some(work) = node_work {
            work.stop().await;
        }
        drop(self.desktop_hosts.lock().await);
        let retired = local_api::retire(&client).await;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.client = None;
            state.suspended = true;
        }
        retired.map_err(self.local_api_client_failure(
            "down (retire node)",
            "could not completely stop the node",
        ))?;
        Ok(ApiResponse::Ok)
    }
}

#[cfg(windows)]
enum ReceiveTarget<'a> {
    Sink(Box<dyn AsyncWrite + Unpin + Send>),
    Path(&'a Path),
}

#[cfg(windows)]
impl ServiceNodeHost {
    async fn stage_cli_receipt(
        &self,
        task_id: &str,
        receipt: &miocube_types::files::FileReceipt,
        dest: ReceiveTarget<'_>,
        cancel: CancellationToken,
    ) -> Result<(), local_api::LocalApiError> {
        self.require_file_data().map_err(|_| {
            local_api::error(
                ApiCode::NoInteractiveCompanion,
                ERR_NO_INTERACTIVE_COMPANION,
            )
        })?;
        let client = self
            .active_client()
            .ok_or_else(|| local_api::error(ApiCode::NotRunning, "the node is not running"))?;
        let saved = client
            .runtime()
            .files
            .saved_cli_file(task_id, receipt)
            .ok_or_else(|| {
                local_api::error(
                    ApiCode::Conflict,
                    "the file receipt does not match a completed receive task",
                )
            })?;
        match dest {
            ReceiveTarget::Sink(writer) => {
                self.file_data
                    .stage_saved_into(receipt, &saved, writer, cancel)
                    .await
            }
            ReceiveTarget::Path(path) => {
                self.file_data
                    .stage_saved_file(receipt, &saved, path, cancel)
                    .await
            }
        }
        .map_err(|error| match error {
            IpcError::NoInteractiveCompanion => local_api::error(
                ApiCode::NoInteractiveCompanion,
                ERR_NO_INTERACTIVE_COMPANION,
            ),
            IpcError::Io(error) if error.kind() == io::ErrorKind::Interrupted => {
                local_api::error(ApiCode::Cancelled, "file staging was cancelled")
            }
            IpcError::Io(error) if error.kind() == io::ErrorKind::InvalidData => local_api::error(
                ApiCode::Conflict,
                "the saved file no longer matches its receipt",
            ),
            _ => local_api::error(ApiCode::Internal, "could not stage the saved file"),
        })
    }
}

#[cfg(windows)]
impl LocalApiHostHooks for ServiceNodeHost {
    fn node(&self) -> LocalApiHostNode {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(client), Some(work)) = (&state.client, &state.node_work) {
            return LocalApiHostNode::Running(LocalApiLiveClient {
                run_id: work.run_id,
                client: client.clone(),
                cancel: work.cancel.clone(),
            });
        }
        LocalApiHostNode::Inactive(if state.opening_existing || state.onboarding_busy {
            ApiStage::Starting
        } else if state.pairing.is_some() {
            ApiStage::Pairing
        } else if state.suspended {
            ApiStage::Down
        } else {
            ApiStage::Unconfigured
        })
    }

    fn lifecycle(self: Arc<Self>, request: &ApiRequest) -> LocalApiHostFuture<'_> {
        Box::pin(async move {
            self.local_api_lifecycle(request)
                .await
                .unwrap_or_else(ApiResponse::from)
        })
    }

    fn set_service(&self, service: Service, enabled: bool) -> LocalApiHostFuture<'_> {
        Box::pin(async move {
            let result = match service {
                Service::Clipboard => {
                    let result = self.set_clipboard_enabled(enabled).await;
                    if result
                        .as_ref()
                        .is_err_and(|error| error.to_string() == SERVICE_CLIPBOARD_UNAVAILABLE)
                    {
                        return local_api::error(
                            ApiCode::NoInteractiveCompanion,
                            SERVICE_CLIPBOARD_UNAVAILABLE,
                        )
                        .into();
                    }
                    result
                }
                Service::Files => self.set_files_enabled(enabled).await,
                Service::Notifications => self.set_notifications_enabled(enabled).await,
                _ => unreachable!("only host-owned services reach this hook"),
            };
            local_api_file_result(result, "could not change the service")
        })
    }

    fn stage_cli_receive_into<'a>(
        &'a self,
        task_id: &'a str,
        receipt: &'a miocube_types::files::FileReceipt,
        dest: Box<dyn AsyncWrite + Unpin + Send>,
        cancel: CancellationToken,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), local_api::LocalApiError>> + Send + 'a>>>
    {
        Some(Box::pin(self.stage_cli_receipt(
            task_id,
            receipt,
            ReceiveTarget::Sink(dest),
            cancel,
        )))
    }

    fn stage_cli_receive_file<'a>(
        &'a self,
        task_id: &'a str,
        receipt: &'a miocube_types::files::FileReceipt,
        dest: &'a Path,
        cancel: CancellationToken,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), local_api::LocalApiError>> + Send + 'a>>>
    {
        Some(Box::pin(self.stage_cli_receipt(
            task_id,
            receipt,
            ReceiveTarget::Path(dest),
            cancel,
        )))
    }

    fn files<'a>(&'a self, operation: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a> {
        Box::pin(async move {
            use LocalApiFileOperation::*;
            let decision = match operation {
                List => {
                    let Some(client) = self.active_client() else {
                        return local_api::error(ApiCode::NotRunning, "the node is not running")
                            .into();
                    };
                    let tasks = client
                        .file_tasks()
                        .iter()
                        .map(|task| {
                            let mut dto = FileTaskStatusDto::from(task);
                            dto.local_path = None;
                            dto
                        })
                        .collect();
                    return ApiResponse::Files { tasks };
                }
                Approve(task) => self.decide_file(task, true),
                Reject(task) => self.decide_file(task, false),
                Cancel(task) => self.cancel_file(task),
                Abandon(task) => {
                    let Some(client) = self.active_client() else {
                        return local_api::error(ApiCode::NotRunning, "the node is not running")
                            .into();
                    };
                    return host_features::abandon_file(&client, task).unwrap_or_else(Into::into);
                }
                Resume(task) => {
                    return local_api_file_result(
                        self.resume_companion_send(task, None, None).await,
                        "could not resume the file transfer",
                    );
                }
                CleanupPartial(task) => {
                    return local_api_file_result(
                        self.cleanup_file_partial(task).await,
                        "could not clean up the partial transfer",
                    );
                }
            };
            match decision {
                Ok(false) => {
                    local_api::error(ApiCode::Conflict, "file task is not awaiting that action")
                        .into()
                }
                result => local_api_file_result(result, "could not update the file transfer"),
            }
        })
    }
}

#[cfg(windows)]
fn local_api_file_result<T>(result: Result<T, ClientError>, message: &'static str) -> ApiResponse {
    match result {
        Ok(_) => ApiResponse::Ok,
        Err(error)
            if matches!(
                error.downcast_ref::<IpcError>(),
                Some(IpcError::NoInteractiveCompanion)
            ) =>
        {
            local_api::error(
                ApiCode::NoInteractiveCompanion,
                ERR_NO_INTERACTIVE_COMPANION,
            )
            .into()
        }
        Err(error)
            if matches!(
                error.downcast_ref::<FileError>(),
                Some(FileError::UnknownTask)
            ) =>
        {
            local_api::error(ApiCode::NotFound, "file task does not exist").into()
        }
        Err(error)
            if matches!(
                error.downcast_ref::<FileError>(),
                Some(FileError::Busy | FileError::RestartRequired)
            ) =>
        {
            local_api::error(ApiCode::Conflict, "file task is not awaiting that action").into()
        }
        Err(_) => local_api::error(ApiCode::Internal, message).into(),
    }
}

async fn service_access(client: &NativeClient) -> Result<Arc<ServiceAccess>, ClientError> {
    let runtime = client.runtime();
    runtime.require_ready()?;
    let node = runtime.node.lock().await;
    runtime.services.lock().await.access_shared(&node)
}

fn service_scope(service: Service) -> Result<String, serde_json::Error> {
    serde_json::from_value(serde_json::to_value(service)?)
}

fn rpc_result<T>(result: Result<T, ClientError>) -> UserControlResponse {
    rpc_response(result.map(|_| UserControlResponse::Ok))
}

fn rpc_response(result: Result<UserControlResponse, ClientError>) -> UserControlResponse {
    match result {
        Ok(response) => response,
        Err(error) => UserControlResponse::Error {
            message: error.to_string(),
        },
    }
}

fn file_data_error(error: IpcError) -> UserControlResponse {
    match error {
        IpcError::NoInteractiveCompanion => UserControlResponse::CodedError {
            code: ERR_NO_INTERACTIVE_COMPANION.to_owned(),
            message: "文件操作需要已连接的交互式用户伴随进程。".to_owned(),
        },
        other => UserControlResponse::Error {
            message: other.to_string(),
        },
    }
}

fn file_rpc_result<T>(result: Result<T, ClientError>) -> UserControlResponse {
    match result {
        Err(error) => match error.downcast::<IpcError>() {
            Ok(error) => file_data_error(*error),
            Err(error) => rpc_result(Err::<(), _>(error)),
        },
        Ok(_) => UserControlResponse::Ok,
    }
}

fn parse_optional_alias(raw: Option<String>) -> Result<Option<DeviceAlias>, String> {
    match raw {
        Some(text) if !text.trim().is_empty() => {
            DeviceAlias::new(&text).map(Some).map_err(|e| e.to_string())
        }
        _ => Ok(None),
    }
}

impl UserControlBackend for ServiceNodeHost {
    fn force_release_desktop_input(&self) {
        if let Some(client) = self.active_client() {
            client.force_release_desktop_input();
        }
    }

    fn handle_request<'a>(
        &'a self,
        request: UserControlRequest,
        runtime: ServiceRuntimeSnapshot,
        event_tx: mpsc::Sender<UserControlServerMessage>,
        conn_cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
        self.handle_request_at_tier(
            request,
            LocalApiAccessTier::Admin,
            runtime,
            event_tx,
            conn_cancel,
        )
    }

    fn handle_request_at_tier<'a>(
        &'a self,
        request: UserControlRequest,
        tier: LocalApiAccessTier,
        runtime: ServiceRuntimeSnapshot,
        event_tx: mpsc::Sender<UserControlServerMessage>,
        conn_cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
        Box::pin(async move {
            if matches!(
                &request,
                UserControlRequest::SetFilesEnabled { enabled: true }
                    | UserControlRequest::SetFileReceiveFolder { .. }
                    | UserControlRequest::SubmitFileShare { .. }
                    | UserControlRequest::CancelFileShare { .. }
                    | UserControlRequest::CancelFile { .. }
                    | UserControlRequest::SavedFilePath { .. }
                    | UserControlRequest::ContinueFile { .. }
                    | UserControlRequest::ClearFilePartial { .. }
                    | UserControlRequest::DecideFile { approve: true, .. }
            ) && !self.file_data.is_attached()
            {
                return file_data_error(IpcError::NoInteractiveCompanion);
            }
            match request {
                UserControlRequest::Ping { seq } => UserControlResponse::Pong { seq },
                UserControlRequest::AcquireViewerInput { .. }
                | UserControlRequest::ReleaseViewerInput { .. } => UserControlResponse::Error {
                    message: "viewer input requires a companion connection".into(),
                },
                request @ (UserControlRequest::VirtualNetworkStatus
                | UserControlRequest::SubnetConflicts { .. }
                | UserControlRequest::VirtualNetworkAcl { .. }
                | UserControlRequest::SetVirtualNetworkEnabled { .. }
                | UserControlRequest::ClaimVirtualIp { .. }
                | UserControlRequest::AcceptSubnetRoute { .. }
                | UserControlRequest::SetVirtualNetworkPool { .. }
                | UserControlRequest::SetVirtualIpRule { .. }
                | UserControlRequest::SetSubnetRule { .. }
                | UserControlRequest::AdvertiseSubnetRoute { .. }
                | UserControlRequest::WithdrawSubnetRoute { .. }
                | UserControlRequest::ApproveSubnetRoute { .. }
                | UserControlRequest::RevokeSubnetRoute { .. }) => {
                    let Some(client) = self.active_client() else {
                        return local_api::error(
                            LocalApiErrorCode::NotRunning,
                            "the node is not running",
                        )
                        .into();
                    };
                    local_api::call_virtual_network(&client, tier, request)
                        .await
                        .unwrap_or_else(Into::into)
                }
                UserControlRequest::GetUiSnapshot => {
                    rpc_response(self.build_ui_snapshot(runtime).await.map(|(snapshot, _)| {
                        UserControlResponse::UiSnapshot {
                            snapshot: Box::new(snapshot),
                        }
                    }))
                }
                UserControlRequest::GetDiagnosticsSnapshot => {
                    let recovery = self.agent_hub.last_recovery_report();
                    let active_companion = self.leases.active_user_companion();
                    let suspended_peers = self
                        .leases
                        .suspended_peers()
                        .into_iter()
                        .map(|bytes| {
                            VerifyingKey::from_bytes(&bytes)
                                .map(|vk| vk.to_string())
                                .unwrap_or_else(|_| hex::encode(bytes))
                        })
                        .collect();
                    UserControlResponse::DiagnosticsSnapshot {
                        snapshot: ServiceDiagnosticsSnapshot {
                            runtime,
                            suspended_peers,
                            active_companion_pid: active_companion.map(|(pid, _)| pid),
                            active_companion_session_id: active_companion.map(|(_, sid)| sid),
                            recovery_interactive_available: recovery
                                .as_ref()
                                .map(|r| r.interactive_available),
                            recovery_display_modes_restored: recovery
                                .as_ref()
                                .map(|r| r.display_modes_restored)
                                .unwrap_or(0),
                            recovery_audio_mute_restored: recovery
                                .as_ref()
                                .map(|r| r.audio_mute_restored)
                                .unwrap_or(false),
                        },
                    }
                }
                UserControlRequest::CreateTeam { alias } => {
                    let alias = match parse_optional_alias(alias) {
                        Ok(a) => a,
                        Err(message) => return UserControlResponse::Error { message },
                    };
                    match self
                        .initialize_client(
                            &conn_cancel,
                            ServiceInitialization::Create(alias, None),
                            false,
                        )
                        .await
                    {
                        Ok(_) => UserControlResponse::Ok,
                        Err(failure) => UserControlResponse::Error {
                            message: failure.into_message(),
                        },
                    }
                }
                UserControlRequest::CreateTeamWithPolicy { alias, policy } => {
                    if let Err(err) = policy.validate() {
                        return UserControlResponse::Error {
                            message: err.to_string(),
                        };
                    }
                    let alias = match parse_optional_alias(alias) {
                        Ok(a) => a,
                        Err(message) => return UserControlResponse::Error { message },
                    };
                    match self
                        .initialize_client(
                            &conn_cancel,
                            ServiceInitialization::Create(alias, Some(policy)),
                            false,
                        )
                        .await
                    {
                        Ok(_) => UserControlResponse::Ok,
                        Err(failure) => UserControlResponse::Error {
                            message: failure.into_message(),
                        },
                    }
                }
                UserControlRequest::SaveNetworkPolicy { policy } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.save_network_policy(policy).await {
                        Ok(snapshot) => UserControlResponse::NetworkPolicySaved { snapshot },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::ResetNetworkPolicyOfficial => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.reset_network_policy_official().await {
                        Ok(snapshot) => UserControlResponse::NetworkPolicySaved { snapshot },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::ProbeCustomNode { url, auth_token } => {
                    let token_ref = auth_token.as_ref().map(|s| s.as_str());
                    let outcome = if let Some(client) = self.active_client() {
                        client
                            .probe_custom_node(&url, token_ref)
                            .await
                            .map_err(|err| err.to_string())
                    } else {
                        crate::node_probe::probe_custom_node(
                            &url,
                            token_ref,
                            std::time::Duration::from_secs(5),
                        )
                        .await
                        .map_err(|err| err.to_string())
                    };
                    match outcome {
                        Ok(result) => UserControlResponse::CustomNodeProbed { result },
                        Err(message) => UserControlResponse::Error { message },
                    }
                }
                UserControlRequest::SaveLocalNetworkPrefs { prefs } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.save_local_network_prefs(prefs).await {
                        Ok(prefs) => UserControlResponse::LocalNetworkPrefsSaved { prefs },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::SetDailyServiceSubprefs { subprefs } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.set_daily_service_subprefs(subprefs).await {
                        Ok(subprefs) => UserControlResponse::DailyServiceSubprefsSaved { subprefs },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::ReprobeMemberDirect { peer } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let peer_id = match peer.parse() {
                        Ok(id) => id,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: format!("invalid peer id: {err}"),
                            };
                        }
                    };
                    match client.reprobe_member_direct(peer_id).await {
                        Ok((ping, _)) => {
                            let links = client.member_links().await;
                            UserControlResponse::PingResult {
                                ping: MemberPingDto::from(&ping),
                                links: MemberLinksDto::from(&links),
                            }
                        }
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::JoinTeam {
                    invitation_text,
                    alias,
                } => {
                    let invitation_text = zeroize::Zeroizing::new(invitation_text);
                    let credential = invitation_text.trim();
                    if credential.starts_with("miocube://guest/") {
                        let Ok(invitation) = GuestInvitation::decode(credential.as_bytes()) else {
                            return local_api::error(
                                LocalApiErrorCode::InvalidArgument,
                                "invalid guest invitation",
                            )
                            .into();
                        };
                        if alias
                            .as_deref()
                            .is_some_and(|alias| !alias.trim().is_empty())
                        {
                            return local_api::error(
                                LocalApiErrorCode::InvalidArgument,
                                "the native guest join does not accept a device alias",
                            )
                            .into();
                        }
                        // Guest admission is redeemed by generation work, not by
                        // issuing a member admission request with the guest ticket.
                        return match self
                            .initialize_client(
                                &conn_cancel,
                                ServiceInitialization::Guest(invitation),
                                true,
                            )
                            .await
                        {
                            Ok(_) => UserControlResponse::Ok,
                            Err(failure) => failure
                                .into_api_failure(local_api::failed(
                                    "could not initialize the guest node",
                                ))
                                .into(),
                        };
                    }
                    let alias = match parse_optional_alias(alias) {
                        Ok(a) => a,
                        Err(message) => return UserControlResponse::Error { message },
                    };
                    let invitation = match ClientInvitation::decode(credential.as_bytes()) {
                        Ok(inv) => inv,
                        Err(_) => {
                            return UserControlResponse::Error {
                                message: "邀请无效，请检查完整链接或二维码".to_owned(),
                            };
                        }
                    };
                    let initial_result = match self
                        .initialize_client(
                            &conn_cancel,
                            ServiceInitialization::Join(invitation, alias),
                            true,
                        )
                        .await
                    {
                        Ok(Some(result)) => result,
                        Ok(None) => unreachable!("a manual join supplies an invitation"),
                        Err(failure) => {
                            return UserControlResponse::Error {
                                message: failure.into_message(),
                            };
                        }
                    };
                    let result = tokio::select! {
                        biased;
                        _ = conn_cancel.cancelled() => return UserControlResponse::Error {
                            message: "会话已断开，已取消未提交操作".to_owned(),
                        },
                        result = initial_result => match result {
                            Ok(result) => result,
                            Err(_) => return UserControlResponse::Error {
                                message: "操作已取消".to_owned(),
                            },
                        },
                    };
                    if let Err(message) = result {
                        self.state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .last_error = Some(message.clone());
                        UserControlResponse::Error { message }
                    } else {
                        UserControlResponse::Ok
                    }
                }
                UserControlRequest::StartPairing { alias } => {
                    match self.start_pairing(alias, &conn_cancel).await {
                        Ok(code) => UserControlResponse::Code { code },
                        Err(failure) => UserControlResponse::Error {
                            message: failure.into_message(),
                        },
                    }
                }
                UserControlRequest::CancelPairing => {
                    match self.cancel_pairing(&conn_cancel).await {
                        Ok(()) => UserControlResponse::Ok,
                        Err(error) => UserControlResponse::Error {
                            message: error.to_string(),
                        },
                    }
                }
                UserControlRequest::CreateInvitation => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.invitation().await.and_then(|inv| Ok(inv.text()?)) {
                        Ok(code) => UserControlResponse::Code { code },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::DeliverInvitation { pairing_text } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let pairing = match PairingInfo::decode(pairing_text.trim().as_bytes()) {
                        Ok(info) => info,
                        Err(_) => {
                            return UserControlResponse::Error {
                                message: "配对信息无效，请扫描新设备显示的二维码".to_owned(),
                            };
                        }
                    };
                    match client.deliver_pairing(&pairing).await {
                        Ok(()) => UserControlResponse::Message {
                            message: "已把邀请发给该设备，等待加入申请。".to_owned(),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::DecideAdmission {
                    applicant,
                    request_id,
                    approve,
                } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let Ok(request) = AdmissionRequest::from_ids(&applicant, &request_id) else {
                        return UserControlResponse::Error {
                            message: "申请人节点 ID 或申请 ID 无效".to_owned(),
                        };
                    };
                    match client.decide_admission(&request, approve).await {
                        Ok(()) => UserControlResponse::Message {
                            message: if approve {
                                "已批准。等待对方保存入网资料。".to_owned()
                            } else {
                                "已拒绝这次加入申请。".to_owned()
                            },
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::ManageDevice { target, action } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let target: VerifyingKey = match target.parse() {
                        Ok(t) => t,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: err.to_string(),
                            };
                        }
                    };
                    let proposal = match client.propose_device_operation(action, target).await {
                        Ok(p) => p,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: err.to_string(),
                            };
                        }
                    };
                    let Some(op_str) = proposal["operation"]["id"].as_str() else {
                        return UserControlResponse::Error {
                            message: "缺少操作标识".to_owned(),
                        };
                    };
                    let operation = match op_str.parse::<p2panda_core::Hash>() {
                        Ok(op) => op,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: format!("invalid operation id: {err}"),
                            };
                        }
                    };
                    let res = if proposal["requires_genesis"] == false {
                        client.execute_device_operation(operation).await.map(|_| ())
                    } else {
                        let id = miocube_types::DigestId::from_bytes(*operation.as_bytes());
                        match host_features::confirmation_routes(&client, id).await {
                            Ok(routes) if routes.confirm_here => {
                                client.confirm_device_operation(operation).await.map(|_| ())
                            }
                            Ok(_) => {
                                return UserControlResponse::Message {
                                    message: format!(
                                        "提案 {operation} 已保存，请选择保管创世凭证的成员逐项确认。"
                                    ),
                                };
                            }
                            Err(error) => return error.into(),
                        }
                    };
                    match res {
                        Ok(()) => UserControlResponse::Message {
                            message: "已保存这次设备权限变更。".to_owned(),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::SaveDeviceAlias { alias } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.set_device_display_name(&alias).await {
                        Ok(()) => UserControlResponse::Message {
                            message: "已保存设备别名。".to_owned(),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::UseSystemDeviceName => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.use_system_device_name().await {
                        Ok(()) => UserControlResponse::Message {
                            message: "已切换为机器名。".to_owned(),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: format!("无法使用机器名。{err}"),
                        },
                    }
                }
                UserControlRequest::LegacyExportRecoveryCard { .. } => UserControlResponse::Error {
                    message: RECOVERY_EXPORT_UPGRADE_REQUIRED.to_owned(),
                },
                UserControlRequest::ExportRecoveryCard { passphrase } => {
                    if conn_cancel.is_cancelled() {
                        return UserControlResponse::Error {
                            message: "会话已断开，已取消未提交操作".to_owned(),
                        };
                    }
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let Ok(permit) = self.recovery_export_permits.clone().try_acquire_owned()
                    else {
                        return UserControlResponse::Error {
                            message: "正在导出另一张恢复卡，请稍后重试。".to_owned(),
                        };
                    };
                    // ADR 0028: Session 0 (LocalSystem) MUST NOT write to a caller-supplied
                    // user filesystem path. Render the card text without marking exported;
                    // the Medium-IL User Companion writes the file and then sends
                    // `MarkRecoveryExported`.
                    let runtime = tokio::runtime::Handle::current();
                    let result = tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        if conn_cancel.is_cancelled() {
                            return Err("会话已断开，已取消未提交操作".into());
                        }
                        runtime.block_on(client.prepare_recovery_file(&passphrase))
                    })
                    .await;
                    match result {
                        Ok(Ok((card_text, origin))) => {
                            *self
                                .issued_recovery_export_origin
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(origin);
                            UserControlResponse::RecoveryCard { card_text, origin }
                        }
                        Ok(Err(err)) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: format!("无法完成恢复卡导出。{err}"),
                        },
                    }
                }
                UserControlRequest::ExportRedactedServiceLog { max_bytes } => {
                    match read_redacted_service_log(
                        runtime.link_log.readable_path.as_deref(),
                        max_bytes,
                    )
                    .await
                    {
                        Ok(text) => UserControlResponse::RedactedLog { text },
                        Err(message) => UserControlResponse::Error { message },
                    }
                }
                UserControlRequest::MarkRecoveryExported { origin } => {
                    if conn_cancel.is_cancelled() {
                        return UserControlResponse::Error {
                            message: "会话已断开，已取消未提交操作".to_owned(),
                        };
                    }
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    rpc_result(self.record_recovery_delivery(&client, origin).await)
                }
                UserControlRequest::AcknowledgeRecoverySaved => {
                    if conn_cancel.is_cancelled() {
                        return UserControlResponse::Error {
                            message: "会话已断开，已取消未提交操作".to_owned(),
                        };
                    }
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.acknowledge_recovery_saved().await {
                        Ok(()) => {
                            self.ensure_desktop_hosts(&client).await;
                            UserControlResponse::Ok
                        }
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::RetryAdmission => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let invitation = {
                        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if conn_cancel.is_cancelled() {
                            return UserControlResponse::Error {
                                message: "会话已断开，已取消未提交操作".to_owned(),
                            };
                        }
                        guard.invitation.clone()
                    };
                    let status = client.status().await;
                    if conn_cancel.is_cancelled() {
                        return UserControlResponse::Error {
                            message: "会话已断开，已取消未提交操作".to_owned(),
                        };
                    }
                    let res = if status.manual_rejected || status.membership_ended {
                        if let Some(invitation) = invitation {
                            client.new_manual_attempt(&invitation).await
                        } else {
                            client.new_saved_manual_attempt().await
                        }
                    } else if status.admission_attempt.is_some() {
                        // The live generation observes this ID even after a
                        // rejection. Do not start a second contact on Conn #1.
                        Ok(())
                    } else if let Some(invitation) = invitation {
                        client.request_admission(&invitation).await.map(|_| ())
                    } else {
                        client.continue_admission(false).await.map(|_| ())
                    };
                    match res {
                        Ok(()) => UserControlResponse::Ok,
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::PingMember { peer } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let peer_id = match peer.parse() {
                        Ok(id) => id,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: format!("invalid peer id: {err}"),
                            };
                        }
                    };
                    let ping = client.ping_member(peer_id).await;
                    let links = client.member_links().await;
                    UserControlResponse::PingResult {
                        ping: MemberPingDto::from(&ping),
                        links: MemberLinksDto::from(&links),
                    }
                }
                UserControlRequest::StartLinkThroughput { token, peer, mode } => {
                    let peer_id = match peer.parse() {
                        Ok(id) => id,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: format!("invalid peer id: {err}"),
                            };
                        }
                    };
                    let host_shutdown = self.shutdown.clone();
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.shutting_down
                        || conn_cancel.is_cancelled()
                        || host_shutdown.is_cancelled()
                    {
                        return UserControlResponse::Error {
                            message: "会话已断开，已取消未提交操作".to_owned(),
                        };
                    }
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let run = match client.reserve_link_throughput(peer_id, mode) {
                        Ok(run) => run,
                        Err(failure) => {
                            return UserControlResponse::CodedError {
                                code: failure.as_str().to_owned(),
                                message: "该对端已有测速进行中".to_owned(),
                            };
                        }
                    };
                    guard
                        .throughput_runs
                        .retain(|_, run| run.owner.upgrade().is_some());
                    if let Some(previous) = guard.throughput_runs.get(&peer_id)
                        && previous.belongs_to(&event_tx)
                        && token <= previous.token
                    {
                        return UserControlResponse::Error {
                            message: "测速标识已使用".to_owned(),
                        };
                    }
                    guard.throughput_runs.insert(
                        peer_id,
                        ControlThroughput {
                            owner: event_tx.downgrade(),
                            token,
                            stop: run.stop_token(),
                        },
                    );
                    while guard.throughput_tasks.try_join_next().is_some() {}
                    // Even an abort before the first poll (e.g. node suspension)
                    // must give the waiter an explicit disconnect, never silence.
                    let disconnect = conn_cancel.clone().drop_guard();
                    guard.throughput_tasks.spawn(async move {
                        let result = tokio::select! {
                            biased;
                            _ = host_shutdown.cancelled() => return,
                            _ = conn_cancel.cancelled() => return,
                            result = run.run(|sample| {
                                if conn_cancel.is_cancelled() || host_shutdown.is_cancelled() {
                                    return;
                                }
                                let _ = event_tx.try_send(UserControlServerMessage::Event {
                                    event: UserControlEvent::ThroughputSample {
                                        token,
                                        peer: peer.clone(),
                                        sample: ThroughputSampleDto::from(&sample),
                                    },
                                });
                            }) => result,
                        };
                        let finish = UserControlServerMessage::Event {
                            event: UserControlEvent::ThroughputFinished {
                                token,
                                peer,
                                result: ThroughputResultDto::from(&result),
                            },
                        };
                        tokio::select! {
                            biased;
                            _ = host_shutdown.cancelled() => {}
                            _ = conn_cancel.cancelled() => {}
                            sent = event_tx.send(finish) => {
                                if sent.is_ok() {
                                    disconnect.disarm();
                                }
                            }
                        }
                    });
                    UserControlResponse::Ok
                }
                UserControlRequest::StopLinkThroughput { token, peer } => {
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Ok(peer_id) = peer.parse::<iroh::EndpointId>()
                        && let Some(run) = guard.throughput_runs.get(&peer_id)
                        && run.token == token
                        && run.belongs_to(&event_tx)
                    {
                        run.stop.cancel();
                    }
                    UserControlResponse::Ok
                }
                UserControlRequest::SetMemberDataRelayEnabled { enabled } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.set_member_data_relay_enabled(enabled).await {
                        Ok(()) => UserControlResponse::Ok,
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::SetPortMapping { upnp, pcp, nat_pmp } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.set_port_mapping_and_wait(upnp, pcp, nat_pmp).await {
                        Ok(status) => UserControlResponse::PortMappingStatus {
                            port_mapping: status.into(),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::PortMappingStatus => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    match client.port_mapping_status().await {
                        Ok(status) => UserControlResponse::PortMappingStatus {
                            port_mapping: status.into(),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::SetFilesEnabled { enabled } => {
                    file_rpc_result(self.set_files_enabled(enabled).await)
                }
                UserControlRequest::SetFilesAccess { peer, allowed } => rpc_result(
                    self.set_local_service_access(Service::Files, &peer, allowed)
                        .await,
                ),
                UserControlRequest::SetFileReceiveFolder { folder } => {
                    let path = match &folder {
                        FileReceiveFolderDto::SystemDownloads => None,
                        FileReceiveFolderDto::ChosenDirectory { path } => Some(path.clone()),
                    };
                    match self.file_data.set_receive_dir(path).await {
                        Ok(_) => UserControlResponse::Ok,
                        Err(error) => file_data_error(error),
                    }
                }
                UserControlRequest::SubmitFileShare { peer, paths } => file_rpc_result(
                    self.submit_companion_share(&peer, paths, &conn_cancel)
                        .await,
                ),
                UserControlRequest::CancelFileShare { group } => rpc_result(
                    self.require_client()
                        .and_then(|client| client.cancel_file_share(group)),
                ),
                UserControlRequest::SavedFilePath { task } => {
                    rpc_response(self.require_client().map(|client| {
                        UserControlResponse::SavedFilePath {
                            // This is journal metadata; only the companion opens the path.
                            path: client
                                .runtime()
                                .files
                                .tasks
                                .status_for(&task)
                                .and_then(|status| status.saved_receive_path().map(Path::to_owned)),
                        }
                    }))
                }
                UserControlRequest::CancelFile { task } => file_rpc_result(self.cancel_file(&task)),
                UserControlRequest::AbandonFile { task } => rpc_result(
                    self.require_client()
                        .and_then(|client| client.abandon_file(&task)),
                ),
                UserControlRequest::ClearFilePartial { task } => {
                    file_rpc_result(self.cleanup_file_partial(&task).await)
                }
                UserControlRequest::CheckFileResult { task } => rpc_result(
                    async { self.require_client()?.check_file_result(&task).await }.await,
                ),
                UserControlRequest::ContinueFile { task, path } => file_rpc_result(
                    self.resume_companion_send(&task, path, Some(&conn_cancel))
                        .await,
                ),
                UserControlRequest::DecideFile { task, approve } => {
                    file_rpc_result(self.decide_file(&task, approve))
                }
                UserControlRequest::SetClipboardEnabled { enabled } => {
                    rpc_result(self.set_clipboard_enabled(enabled).await)
                }
                UserControlRequest::SetClipboardAccess { peer, allowed } => rpc_result(
                    self.set_local_service_access(Service::Clipboard, &peer, allowed)
                        .await,
                ),
                UserControlRequest::SetDesktopInputEnabled { enabled } => {
                    rpc_result(self.set_desktop_input_enabled(enabled).await)
                }
                UserControlRequest::ForceReleaseDesktopInput => {
                    self.force_release_desktop_input();
                    UserControlResponse::Ok
                }
                UserControlRequest::ArrangeDesktopInput { peer, edge, offset } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let peer: VerifyingKey = match peer.parse() {
                        Ok(vk) => vk,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: err.to_string(),
                            };
                        }
                    };
                    match client.arrange_desktop_input(peer, edge, offset).await {
                        Ok(()) => UserControlResponse::Ok,
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::SetDesktopInputPermission { peer, allowed } => {
                    rpc_result(self.set_desktop_input_access(&peer, allowed).await)
                }
                UserControlRequest::RefreshDesktopInputDisplay { peer } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let peer: VerifyingKey = match peer.parse() {
                        Ok(vk) => vk,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: err.to_string(),
                            };
                        }
                    };
                    let _ = client.refresh_desktop_input_display(peer).await;
                    UserControlResponse::Ok
                }
                UserControlRequest::SaveDesktopInputLayout {
                    placements,
                    version,
                } => {
                    let Some(client) = self.active_client() else {
                        return UserControlResponse::Error {
                            message: "节点尚未打开".to_owned(),
                        };
                    };
                    let parsed_version = match version {
                        Some((v, key)) => match key.parse::<VerifyingKey>() {
                            Ok(vk) => Some((v, vk)),
                            Err(err) => {
                                return UserControlResponse::Error {
                                    message: err.to_string(),
                                };
                            }
                        },
                        None => None,
                    };
                    let placements = match placements
                        .into_iter()
                        .map(crate::desktop_input::Placement::try_from)
                        .collect::<Result<Vec<_>, _>>()
                    {
                        Ok(placements) => placements,
                        Err(err) => {
                            return UserControlResponse::Error {
                                message: err.to_string(),
                            };
                        }
                    };
                    match client
                        .save_desktop_input_layout(placements, parsed_version)
                        .await
                    {
                        Ok((rev, vk)) => UserControlResponse::LayoutVersion {
                            version: (rev, vk.to_string()),
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::SetDesktopStreamHostEnabled { enabled } => {
                    rpc_result(self.set_desktop_stream_enabled(enabled).await)
                }
                UserControlRequest::SetDesktopStreamAccess { peer, allowed } => {
                    rpc_result(self.set_desktop_stream_access(&peer, allowed).await)
                }
                UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled } => {
                    match self.agent_hub.save_host_mute_pref(&self.data_dir, enabled) {
                        Ok(()) => UserControlResponse::Ok,
                        Err(err) => UserControlResponse::Error {
                            message: format!("failed to persist host auto-mute preference: {err}"),
                        },
                    }
                }
                UserControlRequest::DisconnectDesktopStreamViewer => {
                    match self.require_client() {
                        Ok(client) => {
                            let _ = client.disconnect_desktop_stream_viewer();
                            client.notify_service_sync();
                            UserControlResponse::Ok
                        }
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::ListTerminalWorkspaces { peer } => {
                    match self.require_client() {
                        Ok(client) => match peer.trim().parse::<iroh::EndpointId>() {
                            Ok(endpoint_id) => match client
                                .request_terminal(
                                    iroh::EndpointAddr::new(endpoint_id),
                                    crate::terminal::TerminalRequest::List,
                                )
                                .await
                            {
                                Ok(value) => {
                                    let workspaces = value
                                        .get("workspaces")
                                        .and_then(|v| v.as_array())
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(|item| {
                                                    item.as_str()
                                                        .map(ToOwned::to_owned)
                                                        .or_else(|| {
                                                            item.get("name")
                                                                .and_then(|n| n.as_str())
                                                                .map(ToOwned::to_owned)
                                                        })
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    UserControlResponse::TerminalWorkspaces { workspaces }
                                }
                                Err(err) => UserControlResponse::Error {
                                    message: err.to_string(),
                                },
                            },
                            Err(err) => UserControlResponse::Error {
                                message: format!("invalid peer endpoint id: {err}"),
                            },
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::EndTerminalWorkspace { peer, workspace } => {
                    match self.require_client() {
                        Ok(client) => match peer.trim().parse::<iroh::EndpointId>() {
                            Ok(endpoint_id) => rpc_result(
                                client
                                    .request_terminal(
                                        iroh::EndpointAddr::new(endpoint_id),
                                        crate::terminal::TerminalRequest::End { workspace },
                                    )
                                    .await
                                    .map(|_| ()),
                            ),
                            Err(err) => UserControlResponse::Error {
                                message: format!("invalid peer endpoint id: {err}"),
                            },
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::CreateTerminalWorkspace { peer, workspace } => {
                    match self.require_client() {
                        Ok(client) => match peer.trim().parse::<iroh::EndpointId>() {
                            Ok(endpoint_id) => match client
                                .create_terminal_workspace(
                                    iroh::EndpointAddr::new(endpoint_id),
                                    workspace,
                                )
                                .await
                            {
                                Ok(workspace) => {
                                    UserControlResponse::TerminalWorkspaceCreated { workspace }
                                }
                                Err(err) => UserControlResponse::Error {
                                    message: err.to_string(),
                                },
                            },
                            Err(err) => UserControlResponse::Error {
                                message: format!("invalid peer endpoint id: {err}"),
                            },
                        },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::TerminalEnvironments => match self.require_client() {
                    Ok(client) => match client.terminal_environments_dto().await {
                        Ok(environments) => {
                            UserControlResponse::TerminalEnvironments { environments }
                        }
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    },
                    Err(err) => UserControlResponse::Error {
                        message: err.to_string(),
                    },
                },
                UserControlRequest::ConfigureTerminalProvider {
                    directory,
                    distribution,
                    enabled,
                } => match self.require_client() {
                    Ok(client) => match client
                        .configure_terminal_provider(directory, distribution, enabled)
                        .await
                    {
                        Ok(config) => UserControlResponse::TerminalProviderConfigured { config },
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    },
                    Err(err) => UserControlResponse::Error {
                        message: err.to_string(),
                    },
                },
                UserControlRequest::ConfigureWebOrigins {
                    origins,
                    trust_roots_pem,
                } => match self.require_client() {
                    Ok(client) => match client
                        .configure_web_origins(origins, trust_roots_pem)
                        .await
                    {
                        Ok((enabled, origins)) => {
                            UserControlResponse::WebOriginsConfigured { enabled, origins }
                        }
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    },
                    Err(err) => UserControlResponse::Error {
                        message: err.to_string(),
                    },
                },
                UserControlRequest::OpenWebProxy { peer, url } => match self.require_client() {
                    Ok(client) => match peer.trim().parse::<iroh::EndpointId>() {
                        Ok(endpoint_id) => match client
                            .open_web_proxy(iroh::EndpointAddr::new(endpoint_id), &url)
                            .await
                        {
                            Ok(session) => UserControlResponse::WebProxyOpened { session },
                            Err(err) => UserControlResponse::Error {
                                message: err.to_string(),
                            },
                        },
                        Err(err) => UserControlResponse::Error {
                            message: format!("invalid peer endpoint id: {err}"),
                        },
                    },
                    Err(err) => UserControlResponse::Error {
                        message: err.to_string(),
                    },
                },
                UserControlRequest::CloseWebProxy { id } => match self.require_client() {
                    Ok(client) => {
                        let closed = client.close_web_proxy(&id).await;
                        UserControlResponse::WebProxyClosed { closed }
                    }
                    Err(err) => UserControlResponse::Error {
                        message: err.to_string(),
                    },
                },
                UserControlRequest::GetRemoteProviderPolicies => {
                    rpc_response(self.remote_provider_policies().await)
                }
                UserControlRequest::SuspendDesktopAppsForTrayExit => {
                    match self.set_tray_exit_suspension(true, &conn_cancel).await {
                        Ok(()) => UserControlResponse::Ok,
                        Err(_) if conn_cancel.is_cancelled() => {
                            local_api::error(LocalApiErrorCode::Cancelled, "伴随进程已断开连接")
                                .into()
                        }
                        Err(error) => local_api::error(
                            LocalApiErrorCode::Busy,
                            format!("桌面应用已挂起，清理尚未确认，请继续退出：{error}"),
                        )
                        .into(),
                    }
                }
                UserControlRequest::PauseNetwork => self.network_lifecycle(false).await,
                UserControlRequest::ResumeNetwork => self.network_lifecycle(true).await,
                UserControlRequest::RunNetcheck => {
                    let (client, generation) = {
                        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        (
                            self.active_client(),
                            state.node_work.as_ref().map(|work| work.cancel.clone()),
                        )
                    };
                    // No live endpoint means local-only diagnostics, without relay probes.
                    let report = tokio::select! {
                        biased;
                        _ = async {
                            match generation {
                                Some(cancel) => cancel.cancelled().await,
                                None => std::future::pending::<()>().await,
                            }
                        } => return local_api::error(LocalApiErrorCode::Cancelled, "the node stopped during netcheck").into(),
                        report = host_features::run_host_netcheck(client.as_deref()) => report,
                    };
                    UserControlResponse::Netcheck(report)
                }
                UserControlRequest::PrepareEncryptedBackup { passphrase } => {
                    let Some(client) = self.active_client() else {
                        return local_api::error(
                            LocalApiErrorCode::NotRunning,
                            "the node is not running",
                        )
                        .into();
                    };
                    host_features::prepare_host_backup(&client, passphrase)
                        .await
                        .map(|envelope| UserControlResponse::EncryptedBackup { envelope })
                        .unwrap_or_else(Into::into)
                }
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::Notifications,
                    enabled,
                } => rpc_result(self.set_notifications_enabled(enabled).await),
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::Notifications,
                    peer,
                    allowed,
                } => rpc_result(
                    self.set_local_service_access(
                        Service::Notifications,
                        &peer.to_string(),
                        allowed,
                    )
                    .await,
                ),
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::Files,
                    enabled,
                } => file_rpc_result(self.set_files_enabled(enabled).await),
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::Clipboard,
                    enabled,
                } => rpc_result(self.set_clipboard_enabled(enabled).await),
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::DesktopInput,
                    enabled,
                } => rpc_result(self.set_desktop_input_enabled(enabled).await),
                UserControlRequest::SetLocalServiceEnabled {
                    service: AclService::DesktopStream,
                    enabled,
                } => rpc_result(self.set_desktop_stream_enabled(enabled).await),
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::Files,
                    peer,
                    allowed,
                } => rpc_result(
                    self.set_local_service_access(Service::Files, &peer.to_string(), allowed)
                        .await,
                ),
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::Clipboard,
                    peer,
                    allowed,
                } => rpc_result(
                    self.set_local_service_access(Service::Clipboard, &peer.to_string(), allowed)
                        .await,
                ),
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::DesktopInput,
                    peer,
                    allowed,
                } => rpc_result(
                    self.set_desktop_input_access(&peer.to_string(), allowed)
                        .await,
                ),
                UserControlRequest::SetLocalServicePeerRule {
                    service: AclService::DesktopStream,
                    peer,
                    allowed,
                } => rpc_result(
                    self.set_desktop_stream_access(&peer.to_string(), allowed)
                        .await,
                ),
                UserControlRequest::ListPrecodes { query } => self.precodes(query).await,
                request @ (UserControlRequest::SetRemoteProviderPolicy { .. }
                | UserControlRequest::SetLocalServiceEnabled { .. }
                | UserControlRequest::SetLocalServicePeerRule { .. }
                | UserControlRequest::CreateGuestInvitation { .. }
                | UserControlRequest::ListGuests
                | UserControlRequest::RevokeGuest { .. }
                | UserControlRequest::QueryRemoteProviderPolicies
                | UserControlRequest::AddServeRule { .. }
                | UserControlRequest::SetServeRuleEnabled { .. }
                | UserControlRequest::RemoveServeRule { .. }
                | UserControlRequest::StartForward { .. }
                | UserControlRequest::StopForward { .. }
                | UserControlRequest::CreatePrecode { .. }
                | UserControlRequest::RevokePrecode { .. }) => {
                    self.call_live_feature(request).await
                }
            }
        })
    }
}

/// Default [`UserViewerSessionOpener`] backed by Session 0's `ServiceNodeHost`.
pub struct ServiceViewerOpener {
    host: Arc<ServiceNodeHost>,
}

impl ServiceViewerOpener {
    pub fn new(host: Arc<ServiceNodeHost>) -> Arc<Self> {
        Arc::new(Self { host })
    }
}

impl UserViewerSessionOpener for ServiceViewerOpener {
    fn open<'a>(
        &'a self,
        peer: VerifyingKey,
        settings: StreamSettings,
    ) -> Pin<
        Box<dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>> + Send + 'a>,
    > {
        self.open_with_capabilities(
            peer,
            settings,
            ViewerCapabilities::desktop(settings.codec),
            ViewerInputIntent::Interactive,
        )
    }

    fn open_with_capabilities<'a>(
        &'a self,
        peer: VerifyingKey,
        settings: StreamSettings,
        caps: ViewerCapabilities,
        input_intent: ViewerInputIntent,
    ) -> Pin<
        Box<dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>> + Send + 'a>,
    > {
        let caps = caps.with_input_intent(input_intent);
        Box::pin(async move {
            let Some(client) = self.host.active_client() else {
                return Err(UserViewerOpenFailure {
                    issue: Some(StreamIssue::Connection),
                    message: "后台服务节点尚未就绪".to_owned(),
                    retryable: true,
                });
            };
            let endpoint_id = iroh::EndpointId::from_bytes(peer.as_bytes()).map_err(|err| {
                UserViewerOpenFailure {
                    issue: Some(StreamIssue::Connection),
                    message: format!("invalid peer endpoint id: {err}"),
                    retryable: false,
                }
            })?;
            let viewer = client
                .open_desktop_stream_with_capabilities_at(endpoint_id.into(), settings, caps)
                .await
                .map_err(|err| UserViewerOpenFailure::from_client_error(&err))?;

            let monitor = viewer.path_monitor.clone();
            let mut session = ProxiedViewerSession::from_native_viewer(viewer);
            if let Some(monitor) = monitor {
                session.route_sampler = Some(Arc::new(move || {
                    Box::pin(std::future::ready(monitor.route()))
                }));
            }
            Ok(session)
        })
    }
}

// =============================================================================
// Session 0 User Bridge Hub & Connection Loops (Conn #1 + Conn #2)
// =============================================================================

#[derive(Clone)]
struct ActiveCompanionSession {
    generation: u64,
    pid: u32,
    session_id: u32,
    sid: String,
    cancel: CancellationToken,
}

/// Source of diagnostic state for the lifetime of a Windows service run.
#[derive(Default)]
pub enum ServiceLinkLog {
    #[default]
    Inactive,
    Live(LinkLogStatus),
    CreationFailed(String),
}

impl ServiceLinkLog {
    fn path(&self) -> Option<&Path> {
        match self {
            Self::Live(log) => Some(log.path()),
            _ => None,
        }
    }

    fn snapshot(&self) -> LinkLogStatusDto {
        let writer = match self {
            Self::Inactive => LinkLogWriterState::Inactive,
            Self::CreationFailed(error) => LinkLogWriterState::Failed {
                error: error.clone(),
            },
            Self::Live(log) => match log.write_error() {
                Some(error) => LinkLogWriterState::Failed { error },
                None => LinkLogWriterState::Recording,
            },
        };
        let readable_path = self.path().and_then(|path| {
            let file = std::fs::File::open(path).ok()?;
            file.metadata().ok()?.is_file().then(|| path.to_owned())
        });
        LinkLogStatusDto {
            readable_path,
            writer,
        }
    }
}

/// Coordinates all incoming User Companion Named Pipe connections inside Session 0.
pub struct UserBridgeHub {
    config: ServiceConfig,
    agent_hub: Arc<AgentBridgeHub>,
    leases: LeaseRegistry,
    link_log: ServiceLinkLog,
    control_backend: Arc<dyn UserControlBackend>,
    viewer_opener: Arc<dyn UserViewerSessionOpener>,
    service_node_host: Option<Arc<ServiceNodeHost>>,
    collab_hub: Arc<CollabHub>,
    file_data: Arc<ServiceFileDataHub>,
    active_companion: Mutex<Option<ActiveCompanionSession>>,
    next_companion_gen: AtomicU64,
    control_permits: Arc<tokio::sync::Semaphore>,
    viewer_permits: Arc<tokio::sync::Semaphore>,
    collab_permits: Arc<tokio::sync::Semaphore>,
}

/// Conn #1 cannot wait for reply capacity on the request loop: the next
/// request may need to release input immediately. Losing a reply instead
/// invalidates this connection, including any partially written archive.
struct UrgentReplies<'a> {
    tx: mpsc::Sender<UserControlServerMessage>,
    connection: &'a CancellationToken,
}

impl<'a> UrgentReplies<'a> {
    fn new(connection: &'a CancellationToken) -> (Self, mpsc::Receiver<UserControlServerMessage>) {
        let (tx, rx) = mpsc::channel(CONTROL_URGENT_CAPACITY);
        (Self { tx, connection }, rx)
    }

    fn reply(&self, request_id: u64, result: UserControlResponse) {
        let message = UserControlServerMessage::Response { request_id, result };
        if let Err(err) = self.tx.try_send(message) {
            self.connection.cancel();
            debug!(request_id, %err, "closing Conn #1: urgent reply unavailable");
        }
    }

    fn overloaded(&self, request_id: u64) {
        self.reply(
            request_id,
            UserControlResponse::Error {
                message: "too many concurrent control RPC requests".to_owned(),
            },
        );
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum ControlWrite {
    Standard(UserControlEnvelope),
    Session(SessionEnvelope),
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionEnvelope {
    request_id: u64,
    session: SessionRequest,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SessionResponse {
    request_id: u64,
    session: SessionReply,
}

enum ControlReply {
    Standard(UserControlResponse),
    Session(SessionReply),
}

struct CompanionRegistration {
    hub: Arc<UserBridgeHub>,
    generation: u64,
    cancel: CancellationToken,
}

impl Drop for CompanionRegistration {
    fn drop(&mut self) {
        let active = self.hub.collab_hub.active();
        self.cancel.cancel();
        if let Some(active) = active
            && active.companion_generation == self.generation
        {
            self.hub
                .collab_hub
                .detach(active.bridge_id, "companion_disconnected");
        }
        let mut slot = self
            .hub
            .active_companion
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot
            .as_ref()
            .is_some_and(|active| active.generation == self.generation)
        {
            *slot = None;
        }
    }
}

const MAX_COLLAB_CONNECTIONS: usize = 2;

impl UserBridgeHub {
    pub fn new(
        config: ServiceConfig,
        agent_hub: Arc<AgentBridgeHub>,
        leases: LeaseRegistry,
        link_log: ServiceLinkLog,
        control_backend: Arc<dyn UserControlBackend>,
        viewer_opener: Arc<dyn UserViewerSessionOpener>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            agent_hub,
            leases,
            link_log,
            control_backend,
            viewer_opener,
            service_node_host: None,
            collab_hub: Arc::new(CollabHub::new()),
            file_data: Arc::new(ServiceFileDataHub::new()),
            active_companion: Mutex::new(None),
            next_companion_gen: AtomicU64::new(1),
            control_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONTROL_HANDSHAKES)),
            viewer_permits: Arc::new(tokio::sync::Semaphore::new(MAX_VIEWER_CONNECTIONS)),
            collab_permits: Arc::new(tokio::sync::Semaphore::new(MAX_COLLAB_CONNECTIONS)),
        })
    }

    pub fn with_service_node_host(
        config: ServiceConfig,
        agent_hub: Arc<AgentBridgeHub>,
        leases: LeaseRegistry,
        link_log: ServiceLinkLog,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        let collab_hub = Arc::new(CollabHub::new());
        #[cfg(windows)]
        agent_hub.configure_companion_drag(&collab_hub);
        let file_data = Arc::new(ServiceFileDataHub::new());
        let host = ServiceNodeHost::with_companion_hubs(
            config.data_dir.clone(),
            Arc::clone(&agent_hub),
            leases.clone(),
            shutdown,
            collab_hub.clone(),
            file_data.clone(),
        );
        let opener = ServiceViewerOpener::new(Arc::clone(&host));
        Arc::new(Self {
            config,
            agent_hub,
            leases,
            link_log,
            control_backend: Arc::clone(&host) as Arc<dyn UserControlBackend>,
            viewer_opener: opener as Arc<dyn UserViewerSessionOpener>,
            service_node_host: Some(host),
            collab_hub,
            file_data,
            active_companion: Mutex::new(None),
            next_companion_gen: AtomicU64::new(1),
            control_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONTROL_HANDSHAKES)),
            viewer_permits: Arc::new(tokio::sync::Semaphore::new(MAX_VIEWER_CONNECTIONS)),
            collab_permits: Arc::new(tokio::sync::Semaphore::new(MAX_COLLAB_CONNECTIONS)),
        })
    }

    pub fn collab_hub(&self) -> &Arc<CollabHub> {
        &self.collab_hub
    }

    #[cfg(test)]
    pub(crate) fn file_data_hub(&self) -> &Arc<ServiceFileDataHub> {
        &self.file_data
    }

    pub fn service_node_host(&self) -> Option<&Arc<ServiceNodeHost>> {
        self.service_node_host.as_ref()
    }

    pub fn config(&self) -> &ServiceConfig {
        &self.config
    }

    pub fn leases(&self) -> &LeaseRegistry {
        &self.leases
    }

    pub fn agent_hub(&self) -> &Arc<AgentBridgeHub> {
        &self.agent_hub
    }

    pub fn runtime_snapshot(&self) -> ServiceRuntimeSnapshot {
        let agent = self.agent_hub.active_agent_info();
        ServiceRuntimeSnapshot {
            run_id: self.service_node_host().and_then(|host| host.run_id()),
            service_name: self.config.service_name.clone(),
            service_pid: std::process::id(),
            link_log: self.link_log.snapshot(),
            agent_connected: agent.is_some(),
            agent_session_id: agent.map(|(_, sid)| sid),
            host_mute_enabled: self.agent_hub.host_mute_enabled(),
            features: None,
            caller_access_tier: None,
        }
    }

    pub fn diagnostics_snapshot(&self) -> ServiceDiagnosticsSnapshot {
        let companion = self.leases.active_user_companion();
        let recovery = self.agent_hub.last_recovery_report();
        ServiceDiagnosticsSnapshot {
            runtime: self.runtime_snapshot(),
            suspended_peers: self
                .leases
                .suspended_peers()
                .into_iter()
                .map(|peer| {
                    VerifyingKey::from_bytes(&peer)
                        .map(|vk| vk.to_string())
                        .unwrap_or_else(|_| {
                            peer.iter().map(|b| format!("{b:02x}")).collect::<String>()
                        })
                })
                .collect(),
            active_companion_pid: companion.map(|(pid, _)| pid),
            active_companion_session_id: companion.map(|(_, sid)| sid),
            recovery_interactive_available: recovery.as_ref().map(|r| r.interactive_available),
            recovery_display_modes_restored: recovery
                .as_ref()
                .map(|r| r.display_modes_restored)
                .unwrap_or(0),
            recovery_audio_mute_restored: recovery
                .as_ref()
                .map(|r| r.audio_mute_restored)
                .unwrap_or(false),
        }
    }

    /// Spawns a server-side Conn #1 handler over an in-memory `tokio::io::duplex`
    /// stream and connects a [`UserControlClient`] to it.
    pub async fn connect_control_duplex(
        self: &Arc<Self>,
        pid: u32,
        session_id: u32,
        shutdown: CancellationToken,
    ) -> Result<
        (
            UserControlClient,
            tokio::task::JoinHandle<Result<(), IpcError>>,
        ),
        IpcError,
    > {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let hub = Arc::clone(self);
        let server_task = tokio::spawn(async move {
            hub.serve_connection(
                server_io,
                ValidatedPipeClient { pid, session_id },
                shutdown,
                CancellationToken::new(),
                move || Some(session_id),
            )
            .await
        });
        let client = UserControlClient::connect_stream(client_io, pid, session_id).await?;
        Ok((client, server_task))
    }

    fn bind_sibling(
        &self,
        role: PipeRole,
        client: ValidatedPipeClient,
        sid: Option<&str>,
    ) -> Result<(u64, CancellationToken), IpcError> {
        self.active_companion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|active| {
                active.pid == client.pid
                    && active.session_id == client.session_id
                    && (!matches!(role, PipeRole::UserFileData | PipeRole::UserCollab)
                        || sid == Some(active.sid.as_str()))
                    && !active.cancel.is_cancelled()
            })
            .map(|active| (active.generation, active.cancel.child_token()))
            .ok_or_else(|| {
                IpcError::UnauthorizedClient(format!(
                    "{role:?} rejected: no matching active UserCompanion Conn #1"
                ))
            })
    }

    /// Serves an in-memory companion connection as Admin using a deterministic test SID.
    pub async fn serve_connection<F>(
        self: &Arc<Self>,
        stream: tokio::io::DuplexStream,
        client: ValidatedPipeClient,
        shutdown: CancellationToken,
        session_cancel: CancellationToken,
        verify_active_session: F,
    ) -> Result<(), IpcError>
    where
        F: FnMut() -> Option<u32> + Send,
    {
        self.serve_connection_with_handshake_permit(
            stream,
            client,
            shutdown,
            session_cancel,
            verify_active_session,
            None,
        )
        .await
    }

    /// Same as [`Self::serve_connection`], releasing the pre-handshake admission
    /// permit as soon as the connection is classified into its role-specific
    /// quota so active Conn #2 viewers can never starve Conn #1 control capacity.
    pub async fn serve_connection_with_handshake_permit<F>(
        self: &Arc<Self>,
        stream: tokio::io::DuplexStream,
        client: ValidatedPipeClient,
        shutdown: CancellationToken,
        session_cancel: CancellationToken,
        verify_active_session: F,
        handshake_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<(), IpcError>
    where
        F: FnMut() -> Option<u32> + Send,
    {
        self.serve_authenticated_connection(
            stream,
            client,
            shutdown,
            session_cancel,
            verify_active_session,
            handshake_permit,
            |_, _, _| {
                Ok(AuthenticatedCompanion::for_duplex(
                    "S-1-5-21-1-2-3-1000",
                    CliPrivilegeTier::Admin,
                ))
            },
        )
        .await
    }

    pub(crate) async fn serve_authenticated_connection<S, F>(
        self: &Arc<Self>,
        mut stream: S,
        client: ValidatedPipeClient,
        shutdown: CancellationToken,
        session_cancel: CancellationToken,
        mut verify_active_session: F,
        handshake_permit: Option<tokio::sync::OwnedSemaphorePermit>,
        authenticate: impl Fn(
            &S,
            ValidatedPipeClient,
            PipeRole,
        ) -> Result<AuthenticatedCompanion, IpcError>
        + Send
        + Sync,
    ) -> Result<(), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: FnMut() -> Option<u32> + Send,
    {
        let mut reader = FrameReader::new();
        let mut control_identity = None;
        let mut control_permit = None;
        let mut registration = None;
        let mut file_binding = None;
        let mut viewer_binding: Option<(CancellationToken, tokio::sync::OwnedSemaphorePermit)> =
            None;
        let mut collab_binding: Option<(
            u64,
            CancellationToken,
            tokio::sync::OwnedSemaphorePermit,
        )> = None;
        let Some((role, lease_guard)) = complete_user_server_handshake_with_registration(
            &mut stream,
            &mut reader,
            client,
            &self.config.service_name,
            &self.leases,
            &shutdown,
            &session_cancel,
            HANDSHAKE_TIMEOUT,
            WRITE_TIMEOUT,
            &mut verify_active_session,
            |stream, role| match role {
                PipeRole::UserCompanion => {
                    let identity = authenticate(stream, client, role)?;
                    let sid = identity.sid.clone();
                    control_identity = Some(identity);
                    Ok(Some(sid))
                }
                PipeRole::UserElevatedControl => {
                    let identity = authenticate(stream, client, role)?;
                    if (identity.request_privilege)(None)? != CliPrivilegeTier::Admin {
                        return Err(IpcError::UnauthorizedClient(
                            "elevated control role requires an elevated administrator token"
                                .to_owned(),
                        ));
                    }
                    let sid = identity.sid.clone();
                    control_identity = Some(identity);
                    Ok(Some(sid))
                }
                PipeRole::UserFileData | PipeRole::UserCollab => {
                    authenticate(stream, client, role).map(|identity| Some(identity.sid))
                }
                _ => Ok(None),
            },
            |role, sid| match role {
                PipeRole::UserCompanion => {
                    let sid = sid.ok_or_else(|| {
                        IpcError::UnauthorizedClient("missing authenticated console SID".into())
                    })?;
                    let permit = Arc::clone(&self.control_permits)
                        .try_acquire_owned()
                        .map_err(|_| {
                            IpcError::UnauthorizedClient(
                                "control admission capacity reached".to_owned(),
                            )
                        })?;
                    let generation = self.next_companion_gen.fetch_add(1, Ordering::AcqRel);
                    let cancel = session_cancel.child_token();
                    {
                        let mut slot = self
                            .active_companion
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(previous) = slot.take() {
                            previous.cancel.cancel();
                        }
                        *slot = Some(ActiveCompanionSession {
                            generation,
                            pid: client.pid,
                            session_id: client.session_id,
                            sid,
                            cancel: cancel.clone(),
                        });
                    }
                    control_permit = Some(permit);
                    registration = Some(CompanionRegistration {
                        hub: Arc::clone(self),
                        generation,
                        cancel,
                    });
                    Ok(())
                }
                PipeRole::UserViewer => {
                    let (_, companion_cancel) = self.bind_sibling(role, client, None)?;
                    let permit = Arc::clone(&self.viewer_permits)
                        .try_acquire_owned()
                        .map_err(|_| {
                            IpcError::UnauthorizedClient(
                                "too many concurrent viewer proxy sessions".to_owned(),
                            )
                        })?;
                    viewer_binding = Some((companion_cancel, permit));
                    Ok(())
                }
                PipeRole::UserCollab => {
                    let (companion_gen, companion_cancel) =
                        self.bind_sibling(role, client, sid.as_deref())?;
                    let permit = Arc::clone(&self.collab_permits)
                        .try_acquire_owned()
                        .map_err(|_| {
                            IpcError::UnauthorizedClient(
                                "too many concurrent UserCollab bridge sessions".to_owned(),
                            )
                        })?;
                    collab_binding = Some((companion_gen, companion_cancel, permit));
                    Ok(())
                }
                PipeRole::UserFileData => {
                    let (_, companion_cancel) = self.bind_sibling(role, client, sid.as_deref())?;
                    let lease = ConnectionLeaseGuard::allocate(self.leases.clone());
                    lease
                        .try_acquire(LeaseKind::UserFileData {
                            session_id: client.session_id,
                        })
                        .map_err(|error| {
                            IpcError::UnauthorizedClient(error.description().to_owned())
                        })?;
                    file_binding = Some((companion_cancel, lease));
                    Ok(())
                }
                PipeRole::UserElevatedControl => {
                    let permit = Arc::clone(&self.control_permits)
                        .try_acquire_owned()
                        .map_err(|_| {
                            IpcError::UnauthorizedClient(
                                "control admission capacity reached".to_owned(),
                            )
                        })?;
                    control_permit = Some(permit);
                    Ok(())
                }
                PipeRole::Agent => Err(IpcError::ProtocolViolation(
                    "unexpected Agent role on user pipe".to_owned(),
                )),
                PipeRole::Cli => Err(IpcError::ProtocolViolation(
                    "CLI role requires the separate CLI pipe".to_owned(),
                )),
            },
        )
        .await?
        else {
            return Ok(());
        };

        match role {
            PipeRole::UserCompanion => {
                drop(handshake_permit);
                let Some(registration) = registration else {
                    return Err(IpcError::ProtocolViolation(
                        "companion registration missing".to_owned(),
                    ));
                };
                let companion_gen = registration.generation;
                let companion_cancel = registration.cancel.clone();
                if let Some(host) = self.service_node_host() {
                    host.set_tray_exit_suspension(false, &companion_cancel)
                        .await
                        .map_err(|error| IpcError::ProtocolViolation(error.to_string()))?;
                }
                let res = self
                    .serve_control_connection(
                        stream,
                        reader,
                        client,
                        control_identity.expect("companion handshake authenticated the SID"),
                        companion_gen,
                        lease_guard,
                        control_permit,
                        shutdown,
                        session_cancel,
                        companion_cancel.clone(),
                        verify_active_session,
                    )
                    .await;
                drop(registration);
                res
            }
            PipeRole::UserViewer => {
                drop(lease_guard);
                let Some((companion_cancel, viewer_permit)) = viewer_binding else {
                    return Err(IpcError::ProtocolViolation(
                        "viewer binding missing".to_owned(),
                    ));
                };
                drop(handshake_permit);
                let res = self
                    .serve_viewer_connection(
                        stream,
                        reader,
                        client,
                        shutdown,
                        session_cancel,
                        companion_cancel,
                        verify_active_session,
                    )
                    .await;
                drop(viewer_permit);
                res
            }
            PipeRole::UserCollab => {
                drop(lease_guard);
                let Some((companion_gen, companion_cancel, collab_permit)) = collab_binding else {
                    return Err(IpcError::ProtocolViolation(
                        "collab binding missing".to_owned(),
                    ));
                };
                // Drop pre-handshake admission permit immediately after classification
                // (matching UserViewer) so active Conn #3 cannot starve Conn #1/#2 handshakes.
                drop(handshake_permit);
                let res = self
                    .collab_hub
                    .serve_connection(
                        stream,
                        reader,
                        client,
                        companion_gen,
                        shutdown,
                        session_cancel,
                        companion_cancel,
                    )
                    .await;
                drop(collab_permit);
                res
            }
            PipeRole::UserFileData => {
                drop(lease_guard);
                drop(handshake_permit);
                let Some((cancel, lease)) = file_binding else {
                    return Err(IpcError::ProtocolViolation(
                        "file data binding missing".to_owned(),
                    ));
                };
                if cancel.is_cancelled() || session_cancel.is_cancelled() {
                    return Ok(());
                }
                let _cancel_on_drop = cancel.clone().drop_guard();
                let run =
                    self.file_data
                        .serve_connection(stream, reader, client, lease, cancel.clone());
                tokio::pin!(run);
                tokio::select! {
                    biased;
                    _ = session_cancel.cancelled() => {
                        cancel.cancel();
                        match tokio::time::timeout(super::collab_bridge::COLLAB_TEARDOWN_BUDGET, &mut run).await {
                            Ok(result) => result,
                            Err(_) => Err(IpcError::Timeout("UserFileData teardown")),
                        }
                    }
                    result = &mut run => result,
                }
            }
            PipeRole::UserElevatedControl => {
                drop(handshake_permit);
                drop(lease_guard);
                self.serve_elevated_control_connection(
                    stream,
                    reader,
                    client,
                    control_identity.expect("elevated handshake authenticated the admin caller"),
                    control_permit,
                    shutdown,
                    session_cancel,
                    verify_active_session,
                )
                .await
            }
            PipeRole::Agent => Err(IpcError::ProtocolViolation(
                "unexpected Agent role on user pipe".to_owned(),
            )),
            PipeRole::Cli => Err(IpcError::ProtocolViolation(
                "CLI role requires the separate CLI pipe".to_owned(),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_elevated_control_connection<S, F>(
        self: &Arc<Self>,
        mut stream: S,
        mut reader: FrameReader,
        client: ValidatedPipeClient,
        identity: AuthenticatedCompanion,
        _control_permit: Option<tokio::sync::OwnedSemaphorePermit>,
        shutdown: CancellationToken,
        session_cancel: CancellationToken,
        mut verify_active_session: F,
    ) -> Result<(), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: FnMut() -> Option<u32>,
    {
        let raw = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            _ = session_cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                reader.read_zeroizing_frame_with_limit(&mut stream, MAX_FRAME_BYTES),
            ) => match res {
                Ok(Ok(frame)) => frame,
                Ok(Err(IpcError::Io(ref err))) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(());
                }
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(IpcError::Timeout("elevated control request")),
            },
        };
        let (kind, payload) = raw;
        if kind != FrameKind::ControlJson {
            return Err(IpcError::ProtocolViolation(
                "binary frame not allowed on UserElevatedControl".to_owned(),
            ));
        }
        let envelope = match serde_json::from_slice::<UserControlEnvelope>(&payload) {
            Ok(env) => ControlWrite::Standard(env),
            Err(_) => {
                let session =
                    serde_json::from_slice::<SessionEnvelope>(&payload).map_err(|_| {
                        IpcError::ProtocolViolation(
                            "malformed UserElevatedControl request".to_owned(),
                        )
                    })?;
                ControlWrite::Session(session)
            }
        };
        drop(payload);

        check_pipe_client_session(
            PipeRole::UserElevatedControl,
            client.pid,
            client.session_id,
            verify_active_session(),
        )?;

        let is_admin = (identity.request_privilege)(None)? == CliPrivilegeTier::Admin;
        let (_, mut empty_urgent) = mpsc::channel::<UserControlServerMessage>(1);
        match envelope {
            ControlWrite::Standard(envelope) => {
                let result = if !is_admin
                    || !super::elevated_control::is_elevatable_request(&envelope.request)
                {
                    local_api::error(
                        LocalApiErrorCode::PermissionDenied,
                        "this operation is not permitted for the authenticated caller",
                    )
                    .into()
                } else {
                    let conn_cancel = session_cancel.child_token();
                    let (out_tx, _out_rx) = mpsc::channel::<UserControlServerMessage>(1);
                    let runtime = self.runtime_snapshot();
                    self.control_backend
                        .handle_request_at_tier(
                            envelope.request,
                            LocalApiAccessTier::Admin,
                            runtime,
                            out_tx,
                            conn_cancel,
                        )
                        .await
                };
                let msg = UserControlServerMessage::Response {
                    request_id: envelope.request_id,
                    result,
                };
                write_control_reply(&mut stream, msg, &mut empty_urgent).await?;
            }
            ControlWrite::Session(envelope) => {
                if !is_admin
                    || !super::elevated_control::is_elevatable_session_request(&envelope.session)
                {
                    let msg = UserControlServerMessage::Response {
                        request_id: envelope.request_id,
                        result: local_api::error(
                            LocalApiErrorCode::PermissionDenied,
                            "this operation is not permitted for the authenticated caller",
                        )
                        .into(),
                    };
                    write_control_reply(&mut stream, msg, &mut empty_urgent).await?;
                } else if let Some(host) = self.service_node_host().cloned() {
                    let mut runtime = self.runtime_snapshot();
                    runtime.caller_access_tier = Some(LocalApiAccessTier::Admin);
                    let pings = Arc::new(PingSessions::default());
                    let conn_cancel = session_cancel.child_token();
                    match host
                        .session_request(envelope.session, runtime, pings, conn_cancel)
                        .await
                    {
                        Ok(session) => {
                            let reply = SessionResponse {
                                request_id: envelope.request_id,
                                session,
                            };
                            write_json_frame_with_timeout(&mut stream, &reply, WRITE_TIMEOUT)
                                .await?;
                        }
                        Err(error) => {
                            let msg = UserControlServerMessage::Response {
                                request_id: envelope.request_id,
                                result: error.into(),
                            };
                            write_control_reply(&mut stream, msg, &mut empty_urgent).await?;
                        }
                    }
                } else {
                    let msg = UserControlServerMessage::Response {
                        request_id: envelope.request_id,
                        result: local_api::error(LocalApiErrorCode::Unsupported, "no service node")
                            .into(),
                    };
                    write_control_reply(&mut stream, msg, &mut empty_urgent).await?;
                }
            }
        }
        let _ = stream.flush().await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_control_connection<S, F>(
        self: &Arc<Self>,
        stream: S,
        mut reader: FrameReader,
        client: ValidatedPipeClient,
        identity: AuthenticatedCompanion,
        companion_gen: u64,
        lease_guard: ConnectionLeaseGuard,
        control_permit: Option<tokio::sync::OwnedSemaphorePermit>,
        shutdown: CancellationToken,
        session_cancel: CancellationToken,
        conn_cancel: CancellationToken,
        mut verify_active_session: F,
    ) -> Result<(), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: FnMut() -> Option<u32>,
    {
        let (mut read_half, mut write_half) = tokio::io::split(stream);

        info!(
            pid = client.pid,
            session_id = client.session_id,
            "User Companion Conn #1 (Control RPC) attached"
        );

        let (urgent, mut urgent_rx) = UrgentReplies::new(&conn_cancel);
        let (out_tx, mut out_rx) =
            mpsc::channel::<UserControlServerMessage>(USER_CONTROL_EVENT_CAPACITY);
        // Reserve before snapshotting. A stalled reader cannot fill the ordinary
        // RPC queue with dozens of complete encrypted archives.
        let (archive_tx, mut archive_rx) = mpsc::channel::<UserControlServerMessage>(1);
        let (session_tx, mut session_rx) = mpsc::channel::<SessionResponse>(MAX_PENDING_USER_RPCS);
        let pings = Arc::new(PingSessions::default());
        let writer_cancel = conn_cancel.clone();
        let writer_session_cancel = session_cancel.clone();
        let writer_exited = CancellationToken::new();
        let writer_exited_signal = writer_exited.clone();
        let mut writer_task = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    _ = writer_session_cancel.cancelled() => break,
                    urgent = urgent_rx.recv() => match urgent {
                        Some(msg) => msg,
                        None => break,
                    },
                    Some(msg) = archive_rx.recv() => msg,
                    Some(reply) = session_rx.recv() => {
                        let outcome = tokio::select! {
                            _ = writer_cancel.cancelled() => break,
                            _ = writer_session_cancel.cancelled() => break,
                            result = write_json_frame_with_timeout(&mut write_half, &reply, WRITE_TIMEOUT) => result,
                        };
                        if matches!(outcome, Err(IpcError::FrameTooLarge { .. })) {
                            UserControlServerMessage::Response {
                                request_id: reply.request_id,
                                result: UserControlResponse::Error { message: "session response exceeds the IPC frame limit".into() },
                            }
                        } else if outcome.is_err() {
                            break;
                        } else {
                            continue;
                        }
                    }
                    item = out_rx.recv() => match item {
                        Some(msg) => msg,
                        None => break,
                    },
                };
                tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    _ = writer_session_cancel.cancelled() => break,
                    result = write_control_reply(&mut write_half, msg, &mut urgent_rx) => {
                        if let Err(err) = result {
                            debug!(%err, "Conn #1 control writer stopped");
                            break;
                        }
                    }
                }
            }
            writer_exited_signal.cancel();
        });

        let inflight_permits = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_USER_RPCS));
        let mut rpc_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

        let loop_result = loop {
            while rpc_tasks.try_join_next().is_some() {}
            let raw = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break Ok(()),
                _ = session_cancel.cancelled() => break Ok(()),
                _ = conn_cancel.cancelled() => break Ok(()),
                _ = writer_exited.cancelled() => break Ok(()),
                frame = reader.read_zeroizing_frame_with_limit(&mut read_half, MAX_FRAME_BYTES) => match frame {
                    Ok(frame) => frame,
                    Err(IpcError::Io(ref err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                        break Ok(());
                    }
                    Err(err) => break Err(err),
                },
            };

            let (kind, payload) = raw;
            if kind != FrameKind::ControlJson {
                break Err(IpcError::ProtocolViolation(
                    "binary frame not allowed on Conn #1 Control RPC".to_owned(),
                ));
            }

            let envelope = match serde_json::from_slice::<UserControlEnvelope>(&payload) {
                Ok(env) => ControlWrite::Standard(env),
                Err(_) => {
                    // Allow clean graceful Shutdown control frames from clients.
                    if let Ok(ControlMessage::Shutdown { .. }) = serde_json::from_slice(&payload) {
                        break Ok(());
                    }
                    let Ok(session) = serde_json::from_slice::<SessionEnvelope>(&payload) else {
                        break Err(IpcError::ProtocolViolation(
                            "malformed Conn #1 request".to_owned(),
                        ));
                    };
                    ControlWrite::Session(session)
                }
            };
            drop(payload);

            let live_session = verify_active_session();
            if let Err(err) = check_pipe_client_session(
                PipeRole::UserCompanion,
                client.pid,
                client.session_id,
                live_session,
            ) {
                break Err(err);
            }

            // An operator change (including an explicit clear) takes effect on
            // the next request, even on an already-open companion connection.
            let effective =
                super::config::resolve_effective_operator_sid(&self.config.data_dir).ok();
            let operator = effective.as_ref().and_then(|op| op.sid());
            let request_id = match &envelope {
                ControlWrite::Standard(env) => env.request_id,
                ControlWrite::Session(env) => env.request_id,
            };
            let permitted = match (identity.request_privilege)(operator) {
                Ok(tier) => {
                    let tier = LocalApiAccessTier::from(tier);
                    let permitted = match &envelope {
                        ControlWrite::Standard(env) => {
                            permits_control_request(tier, &env.request)
                                || matches!(
                                    &env.request,
                                    UserControlRequest::MarkRecoveryExported { origin }
                                        if self
                                            .service_node_host()
                                            .is_some_and(|host| {
                                                host.has_issued_recovery_export_origin(*origin)
                                            })
                                )
                        }
                        ControlWrite::Session(env) => {
                            super::ipc::access_tier_allows(tier, env.session.required_tier())
                        }
                    };
                    permitted.then_some(tier)
                }
                Err(err) => {
                    debug!(%err, "could not authenticate Conn #1 request token");
                    None
                }
            };
            let Some(tier) = permitted else {
                urgent.reply(
                    request_id,
                    local_api::error(
                        LocalApiErrorCode::PermissionDenied,
                        "this operation is not permitted for the authenticated caller",
                    )
                    .into(),
                );
                continue;
            };

            let envelope = match envelope {
                ControlWrite::Standard(env) => env,
                ControlWrite::Session(env) => {
                    let Ok(permit) = inflight_permits.clone().try_acquire_owned() else {
                        urgent.overloaded(request_id);
                        continue;
                    };
                    let Some(host) = self.service_node_host().cloned() else {
                        urgent.reply(
                            request_id,
                            local_api::error(LocalApiErrorCode::Unsupported, "no service node")
                                .into(),
                        );
                        continue;
                    };
                    let mut runtime = self.runtime_snapshot();
                    runtime.caller_access_tier = Some(tier);
                    let replies = session_tx.clone();
                    let errors = out_tx.clone();
                    let pings = pings.clone();
                    let connection = conn_cancel.clone();
                    rpc_tasks.spawn(async move {
                        let _permit = permit;
                        if connection.is_cancelled() { return; }
                        match host.session_request(env.session, runtime, pings, connection.clone()).await {
                            Ok(session) => {
                                tokio::select! {
                                    _ = connection.cancelled() => {}
                                    _ = replies.send(SessionResponse { request_id, session }) => {}
                                }
                            }
                            Err(error) => {
                                tokio::select! {
                                    _ = connection.cancelled() => {}
                                    _ = errors.send(UserControlServerMessage::Response { request_id, result: error.into() }) => {}
                                }
                            }
                        }
                    });
                    continue;
                }
            };
            // Priority non-blocking bypass for emergency desktop-input release
            // over the dedicated urgent writer lane (independent of normal queue).
            if matches!(
                envelope.request,
                UserControlRequest::ForceReleaseDesktopInput
            ) {
                self.control_backend.force_release_desktop_input();
                urgent.reply(envelope.request_id, UserControlResponse::Ok);
                continue;
            }

            // Retire windows in wire order, even at the RPC limit. Only the
            // reply, never the release itself, can be delayed by backpressure.
            let immediate = match &envelope.request {
                UserControlRequest::ReleaseViewerInput { token } => {
                    self.leases
                        .release_viewer_input(lease_guard.connection_id(), *token);
                    Some(UserControlResponse::Ok)
                }
                UserControlRequest::GetDiagnosticsSnapshot => {
                    Some(UserControlResponse::DiagnosticsSnapshot {
                        snapshot: self.diagnostics_snapshot(),
                    })
                }
                _ => None,
            };
            if let Some(result) = immediate {
                let msg = UserControlServerMessage::Response {
                    request_id: envelope.request_id,
                    result,
                };
                if let Err(mpsc::error::TrySendError::Full(msg)) = out_tx.try_send(msg) {
                    let Ok(permit) = Arc::clone(&inflight_permits).try_acquire_owned() else {
                        urgent.overloaded(envelope.request_id);
                        continue;
                    };
                    let tx = out_tx.clone();
                    let send_cancel = conn_cancel.clone();
                    rpc_tasks.spawn(async move {
                        let _permit = permit;
                        tokio::select! {
                            biased;
                            _ = send_cancel.cancelled() => {}
                            _ = tx.send(msg) => {}
                        }
                    });
                }
                continue;
            }

            let Ok(permit) = Arc::clone(&inflight_permits).try_acquire_owned() else {
                urgent.overloaded(envelope.request_id);
                continue;
            };

            let archive_slot = if matches!(
                envelope.request,
                UserControlRequest::PrepareEncryptedBackup { .. }
            ) {
                match archive_tx.clone().try_reserve_owned() {
                    Ok(slot) => Some(slot),
                    Err(_) => {
                        urgent.reply(
                            envelope.request_id,
                            local_api::error(
                                LocalApiErrorCode::Busy,
                                "another backup is in progress",
                            )
                            .into(),
                        );
                        continue;
                    }
                }
            } else {
                None
            };
            let hub = Arc::clone(self);
            let tx = out_tx.clone();
            let task_cancel = conn_cancel.clone();
            // Register synchronously so a cancelled open's release or Conn #1
            // EOF can never race ahead of acquisition. Only wait in the task.
            let conn_id = lease_guard.connection_id();
            let viewer = match &envelope.request {
                UserControlRequest::AcquireViewerInput { peer, token } => Some((
                    *token,
                    lease_guard.acquire_viewer_input(*peer.as_bytes(), *token),
                )),
                _ => None,
            };
            rpc_tasks.spawn(async move {
                let _permit = permit;
                if task_cancel.is_cancelled() {
                    return;
                }
                let result = if let Some((token, ready)) = viewer {
                    match ready {
                        Err(error) => UserControlResponse::Error {
                            message: error.description().into(),
                        },
                        Ok(rx) => match tokio::time::timeout(VIEWER_SUSPEND_TIMEOUT, rx).await {
                            Ok(Ok(())) => UserControlResponse::Ok,
                            Ok(Err(_)) => UserControlResponse::Error {
                                message: "viewer window closed before suspension".into(),
                            },
                            Err(_) => {
                                hub.leases.release_viewer_input(conn_id, token);
                                UserControlResponse::Error {
                                    message: "timed out suspending desktop input".into(),
                                }
                            }
                        },
                    }
                } else if let (
                    UserControlRequest::ExportRedactedServiceLog { max_bytes },
                    Some(path),
                ) = (&envelope.request, hub.link_log.path())
                {
                    match read_redacted_service_log(Some(path), *max_bytes).await {
                        Ok(text) => UserControlResponse::RedactedLog { text },
                        Err(message) => UserControlResponse::Error { message },
                    }
                } else {
                    let mut runtime = hub.runtime_snapshot();
                    if matches!(envelope.request, UserControlRequest::GetUiSnapshot) {
                        runtime.caller_access_tier = Some(tier);
                    }
                    hub.control_backend
                        .handle_request_at_tier(
                            envelope.request,
                            tier,
                            runtime,
                            tx.clone(),
                            task_cancel.clone(),
                        )
                        .await
                };
                if task_cancel.is_cancelled() {
                    return;
                }
                let msg = UserControlServerMessage::Response {
                    request_id: envelope.request_id,
                    result,
                };
                if let Some(slot) = archive_slot {
                    slot.send(msg);
                    return;
                }
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => {}
                    _ = tx.send(msg) => {}
                }
            });
        };

        drop(reader);
        conn_cancel.cancel();
        // Clear generation-matched active companion AND release the session-exclusive
        // `UserCompanion` lease + control permit immediately before draining in-flight
        // RPC/writer tasks so same-session reconnects are never blocked for up to 4s
        // and `active_user_companion()` stops reporting the disconnected PID at once.
        {
            let mut slot = self
                .active_companion
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot
                .as_ref()
                .is_some_and(|active| active.generation == companion_gen)
            {
                *slot = None;
            }
        }
        let _ = lease_guard.release_now();
        drop(control_permit);
        // Both split halves must drop for the peer to see EOF. Do not retain
        // the pipe for the RPC drain, which can outlast the urgent deadline.
        drop(read_half);
        drop(urgent);

        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while rpc_tasks.join_next().await.is_some() {}
        })
        .await;
        rpc_tasks.abort_all();
        let _ = tokio::time::timeout(VIEWER_CLOSE_DRAIN_TIMEOUT, async {
            while rpc_tasks.join_next().await.is_some() {}
        })
        .await;

        drop(out_tx);
        if tokio::time::timeout(Duration::from_secs(2), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
        info!(
            pid = client.pid,
            session_id = client.session_id,
            "User Companion Conn #1 (Control RPC) disconnected"
        );
        loop_result
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_viewer_connection<S, F>(
        self: &Arc<Self>,
        stream: S,
        mut reader: FrameReader,
        client: ValidatedPipeClient,
        shutdown: CancellationToken,
        session_cancel: CancellationToken,
        companion_cancel: CancellationToken,
        mut verify_active_session: F,
    ) -> Result<(), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: FnMut() -> Option<u32>,
    {
        let (mut read_half, mut write_half) = tokio::io::split(stream);

        // First message must carry the settings and input intent for this attempt.
        let open_raw = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            _ = session_cancel.cancelled() => return Ok(()),
            _ = companion_cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_raw_frame(&mut read_half)) => {
                match res {
                    Ok(Ok(frame)) => frame,
                    Ok(Err(err)) => return Err(err),
                    Err(_) => return Err(IpcError::Timeout("UserViewer Open request")),
                }
            }
        };
        let (peer_str, settings, capabilities, input_intent) = match open_raw {
            (FrameKind::ControlJson, payload) => {
                if payload.len() > miocube_core::desktop_stream_wire::HELLO_BYTES {
                    return Err(IpcError::ProtocolViolation("oversized viewer offer".into()));
                }
                let open: ViewerOpen = serde_json::from_slice(&payload)?;
                if open.version != PROTOCOL_VERSION {
                    return Err(IpcError::ProtocolViolation(
                        "unsupported viewer version".into(),
                    ));
                }
                match open.request {
                    UserViewerClientMessage::Open {
                        peer,
                        settings,
                        input_intent,
                    } => (peer, settings, open.capabilities, input_intent),
                    other => {
                        return Err(IpcError::ProtocolViolation(format!(
                            "expected UserViewerClientMessage::Open, got {other:?}"
                        )));
                    }
                }
            }
            _ => {
                return Err(IpcError::ProtocolViolation(
                    "expected ControlJson Open frame on Conn #2".to_owned(),
                ));
            }
        };

        let live_session = verify_active_session();
        check_pipe_client_session(
            PipeRole::UserViewer,
            client.pid,
            client.session_id,
            live_session,
        )?;

        let peer_vk: VerifyingKey = match peer_str.parse() {
            Ok(vk) => vk,
            Err(err) => {
                let _ = write_json_frame_with_timeout(
                    &mut write_half,
                    &UserViewerServerMessage::OpenFailed {
                        issue: Some(StreamIssue::Connection),
                        message: format!("invalid peer verifying key: {err}"),
                        retryable: false,
                    },
                    WRITE_TIMEOUT,
                )
                .await;
                return Ok(());
            }
        };

        // Keep local pipe EOF/Close and companion revocation observable WHILE
        // awaiting the remote viewer opener.
        let session = {
            let open_fut = self.viewer_opener.open_with_capabilities(
                peer_vk,
                settings,
                capabilities,
                input_intent,
            );
            tokio::pin!(open_fut);
            let open_res = loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Ok(()),
                    _ = session_cancel.cancelled() => return Ok(()),
                    _ = companion_cancel.cancelled() => return Ok(()),
                    early_frame = reader.read_raw_frame(&mut read_half) => {
                        match early_frame {
                            Ok((FrameKind::ControlJson, payload)) => {
                                if let Ok(UserViewerClientMessage::Close) =
                                    serde_json::from_slice::<UserViewerClientMessage>(&payload)
                                {
                                    return Ok(());
                                }
                                return Err(IpcError::ProtocolViolation(
                                    "unexpected frame on Conn #2 before Opened".to_owned(),
                                ));
                            }
                            Ok(_) => {
                                return Err(IpcError::ProtocolViolation(
                                    "unexpected binary frame on Conn #2 before Opened".to_owned(),
                                ));
                            }
                            Err(_) => return Ok(()),
                        }
                    }
                    res = &mut open_fut => break res,
                }
            };
            match open_res {
                Ok(session) => session,
                Err(failure) => {
                    let _ = write_json_frame_with_timeout(
                        &mut write_half,
                        &UserViewerServerMessage::OpenFailed {
                            issue: failure.issue,
                            message: failure.message,
                            retryable: failure.retryable,
                        },
                        WRITE_TIMEOUT,
                    )
                    .await;
                    return Ok(());
                }
            }
        };

        let epochs = EpochScope::from(&session.info);
        let scope = SessionScope {
            stream_id: session.info.session_id,
        };
        let initial_route = session.info.initial_route;
        let opened = ViewerOpened {
            version: PROTOCOL_VERSION,
            inputs: input_intent.offered(session.inputs),
            video_capture: session.video_capture,
            audio_capture: session.audio_capture,
            response: UserViewerServerMessage::Opened {
                info: Box::new(session.info),
            },
        };
        write_json_frame_with_timeout(&mut write_half, &opened, WRITE_TIMEOUT).await?;

        info!(
            pid = client.pid,
            session_id = client.session_id,
            peer = %peer_vk,
            "User Companion Conn #2 (Viewer Media Proxy) opened"
        );

        let ProxiedViewerSession {
            mut video,
            mut audio,
            input,
            route_sampler,
            ..
        } = session;

        // Bounded prioritized egress queue (Reliable Control -> Coalesced Route/Cursor
        // -> Lossy Audio -> Lossy 64 KiB Video with epoch hygiene & keyframe recovery).
        let keyframe_needed = Arc::new(Notify::new());
        let egress = ViewerProxyEgress::new(scope, epochs, Arc::clone(&keyframe_needed));
        let writer_egress = egress.clone();
        let conn_cancel = companion_cancel.child_token();
        let writer_abort = CancellationToken::new();
        let writer_cancel = writer_abort.clone();
        let mut writer_task: Option<tokio::task::JoinHandle<()>> = Some(tokio::spawn(async move {
            writer_egress.run_writer(write_half, writer_cancel).await
        }));

        let video_egress = egress.clone();
        let video_cancel = conn_cancel.clone();
        let mut video_task: Option<tokio::task::JoinHandle<io::Result<()>>> =
            Some(tokio::spawn(async move {
                let mut d_sec_at = tokio::time::Instant::now();
                let mut d_frames: u64 = 0;
                let mut d_bytes: u64 = 0;
                let mut d_resets: u64 = 0;
                let mut d_gaps: u64 = 0;
                crate::desktop_stream::diag_log::refresh_enabled();
                loop {
                    if crate::desktop_stream::diag_log::enabled()
                        && d_sec_at.elapsed() >= Duration::from_secs(1)
                    {
                        let ms = d_sec_at.elapsed().as_millis().max(1) as u64;
                        d_sec_at = tokio::time::Instant::now();
                        crate::desktop_stream::diag_log::emit(
                            "viewer-service",
                            &format!(
                                "\"event\":\"sec\",\"ms\":{},\"recv_quic\":{},\"bytes\":{},\"resets\":{},\"gaps\":{}",
                                ms, d_frames, d_bytes, d_resets, d_gaps
                            ),
                        );
                        d_frames = 0;
                        d_bytes = 0;
                        d_resets = 0;
                        d_gaps = 0;
                    }
                    let event = tokio::select! {
                        biased;
                        _ = video_cancel.cancelled() => break Ok(()),
                        res = video.next_event() => match res {
                            Ok(ev) => ev,
                            Err(err) => break Err(err),
                        },
                    };
                    let delivered = match event {
                        ViewerMediaEvent::Frame { media_epoch, frame } => {
                            d_frames += 1;
                            d_bytes += frame.data.len() as u64;
                            video_egress.push_video(media_epoch, frame);
                            true
                        }
                        ViewerMediaEvent::Cursor(update) => {
                            video_egress.push_cursor(update);
                            true
                        }
                        ViewerMediaEvent::EpochReset {
                            media_epoch,
                            reason,
                            rotation,
                            codec,
                            encoder_name,
                            width,
                            height,
                        } => {
                            d_resets += 1;
                            if crate::desktop_stream::diag_log::enabled() {
                                crate::desktop_stream::diag_log::emit(
                                    "viewer-service",
                                    &format!(
                                        "\"event\":\"epoch_reset\",\"epoch\":{},\"reason\":\"{:?}\",\"w\":{},\"h\":{}",
                                        media_epoch, reason, width, height
                                    ),
                                );
                            }
                            video_egress.push_control(UserViewerServerMessage::EpochReset {
                                media_epoch,
                                reason,
                                rotation,
                                codec,
                                encoder_name,
                                width,
                                height,
                            })
                        }
                        ViewerMediaEvent::SequenceGap {
                            media_epoch,
                            expected,
                            got,
                        } => {
                            d_gaps += 1;
                            if crate::desktop_stream::diag_log::enabled() {
                                crate::desktop_stream::diag_log::emit(
                                    "viewer-service",
                                    &format!(
                                        "\"event\":\"seq_gap\",\"epoch\":{},\"expected\":{},\"got\":{}",
                                        media_epoch, expected, got
                                    ),
                                );
                            }
                            video_egress.push_control(UserViewerServerMessage::SequenceGap {
                                media_epoch,
                                expected,
                                got,
                            })
                        }
                        ViewerMediaEvent::DisplaysUpdated {
                            displays,
                            active_display_id,
                            mode_notice,
                        } => video_egress.push_control(UserViewerServerMessage::DisplaysUpdated {
                            displays,
                            active_display_id,
                            mode_notice,
                        }),
                        ViewerMediaEvent::CtrlAltDelResult { outcome, detail } => video_egress
                            .push_control(UserViewerServerMessage::CtrlAltDelResult {
                                outcome,
                                detail,
                            }),
                        ViewerMediaEvent::HostTelemetry { encode_us } => video_egress
                            .push_control(UserViewerServerMessage::HostTelemetry { encode_us }),
                    };
                    if !delivered {
                        break Ok(());
                    }
                }
            }));

        let audio_egress = egress.clone();
        let audio_cancel = conn_cancel.clone();
        let mut audio_task: Option<tokio::task::JoinHandle<()>> = Some(tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    biased;
                    _ = audio_cancel.cancelled() => break,
                    res = audio.next_event() => match res {
                        Ok(ev) => ev,
                        Err(_) => break,
                    },
                };
                match event {
                    ViewerAudioEvent::Frame { audio_epoch, frame } => {
                        audio_egress.push_audio(audio_epoch, frame);
                    }
                    ViewerAudioEvent::EpochReset {
                        audio_epoch,
                        reason,
                    } => {
                        if !audio_egress.push_control(UserViewerServerMessage::AudioEpochReset {
                            audio_epoch,
                            reason,
                        }) {
                            break;
                        }
                    }
                    ViewerAudioEvent::StateChanged { state, host_muted } => {
                        if !audio_egress.push_control(UserViewerServerMessage::AudioStateChanged {
                            state,
                            host_muted,
                        }) {
                            break;
                        }
                    }
                }
            }
        }));

        let route_egress = egress.clone();
        let route_cancel = conn_cancel.clone();
        let mut route_task: Option<tokio::task::JoinHandle<()>> = route_sampler.map(|sampler| {
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(ROUTE_POLL_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_route = initial_route;
                loop {
                    tokio::select! {
                        biased;
                        _ = route_cancel.cancelled() => break,
                        _ = tick.tick() => {
                            let next = sampler().await;
                            if next != last_route {
                                last_route = next;
                                route_egress.push_route(next);
                            }
                        }
                    }
                }
            })
        });

        // Dedicated upstream writer task so slow/blocked QUIC sends NEVER block
        // Conn #2 from observing local pipe EOF, shutdown, or companion revocation.
        enum UpstreamViewerCmd {
            UpdateSettings(StreamSettings),
            SetAudioEnabled(bool),
            RequestKeyframe(u64, KeyframeReason),
            Input(u64, ViewerEvent),
        }
        let (up_tx, mut up_rx) = mpsc::channel::<QueuedCommand<UpstreamViewerCmd>>(64);
        let mut tail = PointerTail(None);
        let (up_keyframe_tx, mut up_keyframe_rx) = watch::channel(None::<(u64, KeyframeReason)>);
        let (up_presented_tx, mut up_presented_rx) = watch::channel(None::<(u64, u64, u64)>);
        let upstream_cancel = conn_cancel.clone();
        let upstream_egress = egress.clone();
        let upstream_kf_notify = Arc::clone(&keyframe_needed);
        let mut upstream_task: Option<
            tokio::task::JoinHandle<(Box<dyn ProxiedViewerInput>, HeldControls, ViewerCloseNotice)>,
        > = Some(tokio::spawn(async move {
            let mut input = input;
            let mut shadow_held = HeldControls::default();
            let close_notice = loop {
                tokio::select! {
                    biased;
                    _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                    _ = upstream_kf_notify.notified() => {
                        let epoch = upstream_egress.current_media_epoch();
                        let kf_res = tokio::select! {
                            biased;
                            _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                            res = input.request_keyframe(epoch, KeyframeReason::SequenceGap) => res,
                        };
                        if let Err(err) = kf_res {
                            break ViewerCloseNotice::from_io(&err);
                        }
                    }
                    changed = up_keyframe_rx.changed() => {
                        if changed.is_err() { break ViewerCloseNotice::default(); }
                        let request = *up_keyframe_rx.borrow_and_update();
                        if let Some((media_epoch, reason)) = request {
                            let res = tokio::select! {
                                biased;
                                _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                res = input.request_keyframe(media_epoch, reason) => res,
                            };
                            if let Err(err) = res {
                                break ViewerCloseNotice::from_io(&err);
                            }
                        }
                    }
                    cmd = up_rx.recv() => {
                        let Some(cmd) = cmd else { break ViewerCloseNotice::default() };
                        match cmd.take() {
                            UpstreamViewerCmd::UpdateSettings(settings) => {
                                let res = tokio::select! {
                                    biased;
                                    _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                    res = input.update_settings(settings) => res,
                                };
                                if let Err(err) = res {
                                    break ViewerCloseNotice::from_io(&err);
                                }
                            }
                            UpstreamViewerCmd::SetAudioEnabled(enabled) => {
                                let res = tokio::select! {
                                    biased;
                                    _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                    res = input.set_audio_enabled(enabled) => res,
                                };
                                if let Err(err) = res {
                                    break ViewerCloseNotice::from_io(&err);
                                }
                            }
                            UpstreamViewerCmd::RequestKeyframe(media_epoch, reason) => {
                                let res = tokio::select! {
                                    biased;
                                    _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                    res = input.request_keyframe(media_epoch, reason) => res,
                                };
                                if let Err(err) = res {
                                    break ViewerCloseNotice::from_io(&err);
                                }
                            }
                            UpstreamViewerCmd::Input(generation, event) => {
                                if generation != upstream_egress.current_media_epoch() {
                                    continue;
                                }
                                match event {
                                    ViewerEvent::ReleaseInput => {
                                        let res = tokio::select! {
                                            biased;
                                            _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                            res = input.send(ViewerEvent::ReleaseInput) => res,
                                        };
                                        match res {
                                            Ok(()) => {
                                                // Clear shadow state ONLY after ReleaseInput succeeds.
                                                shadow_held = HeldControls::default();
                                            }
                                            Err(err) => break ViewerCloseNotice::from_io(&err),
                                        }
                                    }
                                    ViewerEvent::SendCtrlAltDel => {
                                        for release in shadow_held.releases() {
                                            let res = tokio::select! {
                                                biased;
                                                _ = upstream_cancel.cancelled() => break,
                                                res = input.send(release.clone()) => res,
                                            };
                                            if res.is_ok() {
                                                shadow_held.record(release);
                                            } else {
                                                break;
                                            }
                                        }
                                        if upstream_cancel.is_cancelled() {
                                            break ViewerCloseNotice::default();
                                        }
                                        let res = tokio::select! {
                                            biased;
                                            _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                            res = input.send(ViewerEvent::SendCtrlAltDel) => res,
                                        };
                                        if let Err(err) = res {
                                            break ViewerCloseNotice::from_io(&err);
                                        }
                                    }
                                    other => {
                                        // Record press in shadow state before send so a mid-send
                                        // disconnect errs on the safe side and releases it; record
                                        // release only after send succeeds.
                                        let is_release = matches!(
                                            other,
                                            ViewerEvent::Key { down: false, .. }
                                                | ViewerEvent::Button { down: false, .. }
                                        );
                                        if !is_release {
                                            shadow_held.record(other.clone());
                                        }
                                        let res = tokio::select! {
                                            biased;
                                            _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                            res = input.send(other.clone()) => res,
                                        };
                                        match res {
                                            Ok(()) => {
                                                if is_release {
                                                    shadow_held.record(other.clone());
                                                }
                                            }
                                            Err(err) => break ViewerCloseNotice::from_io(&err),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    changed = up_presented_rx.changed() => {
                        if changed.is_err() {
                            break ViewerCloseNotice::default();
                        }
                        let presented = *up_presented_rx.borrow_and_update();
                        if let Some((generation, media_epoch, sequence)) = presented {
                            if generation != upstream_egress.current_media_epoch() {
                                continue;
                            }
                            let res = tokio::select! {
                                biased;
                                _ = upstream_cancel.cancelled() => break ViewerCloseNotice::default(),
                                res = input.send(ViewerEvent::Presented { media_epoch, sequence }) => res,
                            };
                            if let Err(err) = res {
                                break ViewerCloseNotice::from_io(&err);
                            }
                        }
                    }
                }
            };
            (input, shadow_held, close_notice)
        }));

        let mut graceful_close = false;
        let mut video_paused = false;
        let close_notice = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break ViewerCloseNotice::reason("service shutting down"),
                _ = session_cancel.cancelled() => break ViewerCloseNotice::reason("console session changed"),
                _ = companion_cancel.cancelled() => break ViewerCloseNotice::reason("companion control connection closed"),
                video_res = async {
                    match video_task.as_mut() {
                        Some(handle) => handle.await,
                        None => std::future::pending().await,
                    }
                } => {
                    video_task = None;
                    match video_res {
                        Ok(Ok(())) => break ViewerCloseNotice::default(),
                        Ok(Err(err)) => break ViewerCloseNotice::from_io(&err),
                        Err(err) => break ViewerCloseNotice::reason(err.to_string()),
                    }
                }
                _ = async {
                    match writer_task.as_mut() {
                        Some(handle) => handle.await,
                        None => std::future::pending().await,
                    }
                } => {
                    writer_task = None;
                    break ViewerCloseNotice::reason("viewer pipe writer closed");
                }
                up_res = async {
                    match upstream_task.as_mut() {
                        Some(handle) => handle.await,
                        None => std::future::pending().await,
                    }
                } => {
                    upstream_task = None;
                    match up_res {
                        Ok((mut input, shadow_held, notice)) => {
                            let _ = tokio::time::timeout(
                                VIEWER_RELEASE_TIMEOUT,
                                input.release_and_finish(&shadow_held),
                            )
                            .await;
                            break notice;
                        }
                        Err(err) => break ViewerCloseNotice::reason(err.to_string()),
                    }
                }
                frame = reader.read_raw_frame(&mut read_half) => {
                    match frame {
                        Ok((FrameKind::ControlJson, payload)) => {
                            let ViewerCommandEnvelope {
                                geometry_generation,
                                request: mut msg,
                                video_paused: visibility,
                            } = match serde_json::from_slice(&payload) {
                                Ok(msg) => msg,
                                Err(err) => break ViewerCloseNotice::reason(format!("invalid viewer control frame: {err}")),
                            };
                            let live_session = verify_active_session();
                            if check_pipe_client_session(
                                PipeRole::UserViewer,
                                client.pid,
                                client.session_id,
                                live_session,
                            ).is_err() {
                                break ViewerCloseNotice::reason("console session no longer active");
                            }
                            if let Some(paused) = visibility {
                                tail.0 = None;
                                match (paused, &mut msg) {
                                    (true, UserViewerClientMessage::Input { event: ViewerEvent::ReleaseInput }) => {
                                        egress.set_video_paused(true);
                                    }
                                    (false, UserViewerClientMessage::RequestKeyframe { media_epoch, reason: KeyframeReason::Explicit }) => {
                                        if !egress.set_video_paused(false) {
                                            continue;
                                        }
                                        *media_epoch = egress.current_media_epoch();
                                    }
                                    _ => break ViewerCloseNotice::reason("invalid viewer visibility command"),
                                }
                                video_paused = paused;
                            }
                            if !matches!(
                                msg,
                                UserViewerClientMessage::Input {
                                    event: ViewerEvent::Pointer { .. }
                                        | ViewerEvent::Presented { .. }
                                }
                            ) {
                                tail.0 = None;
                            }
                            if video_paused {
                                match &msg {
                                    UserViewerClientMessage::RequestKeyframe { .. } => continue,
                                    UserViewerClientMessage::Input { event }
                                        if !matches!(event, ViewerEvent::ReleaseInput | ViewerEvent::KeepAlive) => continue,
                                    _ => {}
                                }
                            }
                            match msg {
                                UserViewerClientMessage::Close => {
                                    graceful_close = true;
                                    break ViewerCloseNotice::default();
                                }
                                UserViewerClientMessage::UpdateSettings { settings } => {
                                    if up_tx.try_send(QueuedCommand::Ordered(UpstreamViewerCmd::UpdateSettings(settings))).is_err() {
                                        break ViewerCloseNotice::reason("upstream viewer control queue full");
                                    }
                                }
                                UserViewerClientMessage::SetAudioEnabled { enabled } => {
                                    if up_tx.try_send(QueuedCommand::Ordered(UpstreamViewerCmd::SetAudioEnabled(enabled))).is_err() {
                                        break ViewerCloseNotice::reason("upstream viewer control queue full");
                                    }
                                }
                                UserViewerClientMessage::RequestKeyframe {
                                    media_epoch,
                                    reason,
                                } => {
                                    if let Err(mpsc::error::TrySendError::Full(_)) =
                                        up_tx.try_send(QueuedCommand::Ordered(UpstreamViewerCmd::RequestKeyframe(
                                            media_epoch,
                                            reason,
                                        )))
                                    {
                                        // Preserve FIFO causal order with UpdateSettings/SetAudioEnabled/Input
                                        // when `up_tx` has room, and fall back to the coalesced watch slot
                                        // under upstream pressure so keyframe recovery is never dropped.
                                        up_keyframe_tx.send_replace(Some((media_epoch, reason)));
                                    }
                                }
                                UserViewerClientMessage::Input { event } => {
                                    if payload.len() > miocube_core::desktop_stream_wire::VIEWER_CONTROL_BYTES {
                                        break ViewerCloseNotice::reason("oversized viewer input");
                                    }
                                    if input_intent == ViewerInputIntent::ViewOnly
                                        && !matches!(event, ViewerEvent::Presented { .. } | ViewerEvent::KeepAlive | ViewerEvent::RequestKeyframe { .. })
                                    {
                                        continue;
                                    }
                                    if let ViewerEvent::Presented {
                                        media_epoch,
                                        sequence,
                                    } = event
                                    {
                                        up_presented_tx.send_replace(Some((
                                            geometry_generation,
                                            media_epoch,
                                            sequence,
                                        )));
                                        continue;
                                    }
                                    let pointer = matches!(event, ViewerEvent::Pointer { .. })
                                        .then_some(geometry_generation);
                                    let cmd = UpstreamViewerCmd::Input(geometry_generation, event);
                                    if let Some(queued) = tail.queue(pointer, cmd)
                                        && up_tx.try_send(queued).is_err()
                                    {
                                        // Never inject a button with a silently lost position.
                                        break ViewerCloseNotice::reason("upstream viewer input queue full");
                                    }
                                }
                                UserViewerClientMessage::Open { .. } => {
                                    break ViewerCloseNotice::reason("duplicate Open on Conn #2");
                                }
                            }
                        }
                        Ok((FrameKind::BinaryPayload, _)) => {
                            break ViewerCloseNotice::reason("unexpected binary frame from viewer client");
                        }
                        Err(IpcError::Io(ref err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                            break ViewerCloseNotice::reason("viewer pipe EOF");
                        }
                        Err(err) => break ViewerCloseNotice::reason(err.to_string()),
                    }
                }
            }
        };

        // Acknowledge the close independently of upstream input cleanup.
        egress.close(close_notice);
        let close_deadline = tokio::time::Instant::now() + VIEWER_CLOSE_DRAIN_TIMEOUT;

        // Cancel upstream task so we immediately reclaim `(input, shadow_held)`
        // even if a previous QUIC send was stalled, then flush shadow HeldControls +
        // ReleaseInput with a bounded timeout!
        conn_cancel.cancel();
        drop(up_tx);
        drop(up_keyframe_tx);
        drop(up_presented_tx);
        if let Some(task) = upstream_task.take() {
            if let Ok(Ok((mut input, shadow_held, _))) =
                tokio::time::timeout(Duration::from_millis(500), task).await
            {
                let _ = tokio::time::timeout(
                    VIEWER_RELEASE_TIMEOUT,
                    input.release_and_finish(&shadow_held),
                )
                .await;
            }
        }

        if let Some(task) = audio_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = route_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = video_task.take() {
            task.abort();
            let _ = task.await;
        }
        // Permit a bounded terminal-control drain so `Closed { reason }` is
        // written to the pipe before aborting the writer task.
        if let Some(mut task) = writer_task.take() {
            if tokio::time::timeout_at(close_deadline, &mut task)
                .await
                .is_err()
            {
                writer_abort.cancel();
                task.abort();
                let _ = task.await;
            }
        }
        if graceful_close {
            // A completed pipe write can still have unread bytes. Let the
            // companion close its endpoint after consuming the receipt.
            let _ = tokio::time::timeout_at(close_deadline, read_half.read(&mut [0u8; 1])).await;
        }

        info!(
            pid = client.pid,
            session_id = client.session_id,
            peer = %peer_vk,
            "User Companion Conn #2 (Viewer Media Proxy) closed"
        );
        Ok(())
    }
}

// =============================================================================
// Bounded 4-Priority Egress Scheduler for Conn #2 (Zero-HoL + 64 KiB Video)
// =============================================================================

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ViewerCloseNotice {
    issue: Option<StreamIssue>,
    reason: Option<String>,
}

impl ViewerCloseNotice {
    fn reason(reason: impl Into<String>) -> Self {
        Self {
            issue: None,
            reason: Some(reason.into()),
        }
    }

    fn from_io(err: &io::Error) -> Self {
        Self {
            issue: crate::desktop_stream::terminal_stream_issue_from_io(err),
            reason: Some(err.to_string()),
        }
    }
}

struct ViewerProxyEgressState {
    presentation: ViewerPresentation,
    awaiting_restore_idr: bool,
    closed: bool,
    close_receipt: Option<UserViewerServerMessage>,
    video_reset: Option<UserViewerServerMessage>,
    audio_reset: Option<UserViewerServerMessage>,
    audio_state: Option<UserViewerServerMessage>,
    video_control: VecDeque<UserViewerServerMessage>,
    pending_route: Option<Option<(MemberPathKind, Option<u64>)>>,
    cursor: Option<CursorUpdate>,
    media: MediaEgress,
}

impl ViewerProxyEgressState {
    fn finish(&mut self, notice: ViewerCloseNotice) {
        if !self.closed {
            self.closed = true;
            self.close_receipt = Some(UserViewerServerMessage::Closed {
                issue: notice.issue,
                reason: notice.reason,
            });
            self.video_reset = None;
            self.audio_reset = None;
            self.audio_state = None;
            self.video_control.clear();
            self.pending_route = None;
            self.cursor = None;
            self.media.discard_pending();
        }
    }
}

#[derive(Clone)]
struct ViewerProxyEgress {
    state: Arc<Mutex<ViewerProxyEgressState>>,
    notify: Arc<Notify>,
    keyframe_needed: Arc<Notify>,
}

enum NextViewerOut {
    Control(UserViewerServerMessage),
    Frame(IpcFrame),
    Closed,
}

fn push_viewer_notice<T>(queue: &mut VecDeque<T>, capacity: usize, notice: T) {
    if queue.len() == capacity {
        // An older notice of the same kind is least useful when catching up.
        let kind = std::mem::discriminant(&notice);
        queue.retain(|pending| std::mem::discriminant(pending) != kind);
        if queue.len() == capacity {
            queue.pop_front();
        }
    }
    queue.push_back(notice);
}

impl ViewerProxyEgress {
    fn new(session: SessionScope, epochs: EpochScope, keyframe_needed: Arc<Notify>) -> Self {
        Self {
            state: Arc::new(Mutex::new(ViewerProxyEgressState {
                presentation: ViewerPresentation::default(),
                awaiting_restore_idr: false,
                closed: false,
                close_receipt: None,
                video_reset: None,
                audio_reset: None,
                audio_state: None,
                video_control: VecDeque::new(),
                pending_route: None,
                cursor: None,
                media: MediaEgress::new(
                    MediaWire::ViewerProxy,
                    session,
                    epochs,
                    USER_VIEWER_AUDIO_CAPACITY,
                    USER_VIEWER_VIDEO_CAPACITY,
                ),
            })),
            notify: Arc::new(Notify::new()),
            keyframe_needed,
        }
    }

    fn current_media_epoch(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .media
            .media_epoch()
    }

    /// Each track's latest epoch barrier and its media purge are published
    /// atomically. Ordinary control backlog cannot consume either barrier slot.
    fn push_control(&self, msg: UserViewerServerMessage) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return false;
        }
        match &msg {
            UserViewerServerMessage::EpochReset { media_epoch, .. } => {
                if s.media.reset_video(*media_epoch) {
                    s.awaiting_restore_idr = false;
                    s.video_control.retain(|pending| {
                        !matches!(pending, UserViewerServerMessage::SequenceGap { media_epoch: epoch, .. }
                            if epoch < media_epoch)
                    });
                    s.video_reset = Some(msg);
                }
            }
            UserViewerServerMessage::AudioEpochReset { audio_epoch, .. } => {
                if s.media.reset_audio(*audio_epoch) {
                    s.audio_reset = Some(msg);
                }
            }
            UserViewerServerMessage::AudioStateChanged { .. } => s.audio_state = Some(msg),
            UserViewerServerMessage::SequenceGap { media_epoch, .. }
                if *media_epoch < s.media.media_epoch() => {}
            _ => push_viewer_notice(&mut s.video_control, USER_VIEWER_CONTROL_CAPACITY, msg),
        }
        drop(s);
        self.notify.notify_one();
        true
    }

    /// Coalesces latest-only route state (including explicit `None` when the
    /// selected path disappears) without competing with reliable control messages.
    fn push_route(&self, route: Option<(MemberPathKind, Option<u64>)>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        s.pending_route = Some(route);
        drop(s);
        self.notify.notify_one();
    }

    fn push_cursor(&self, update: CursorUpdate) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        match &mut s.cursor {
            Some(prev) => prev.merge(update),
            None => s.cursor = Some(update),
        }
        drop(s);
        self.notify.notify_one();
    }

    fn push_audio(&self, audio_epoch: u64, frame: AudioFrame) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        let scope = TrackScope {
            session: s.media.session(),
            epoch: audio_epoch,
        };
        if s.media.push_audio(ScopedFrame { scope, frame }).is_ok() {
            drop(s);
            self.notify.notify_one();
        }
    }

    // Discard the partial GOP on hide, without disturbing audio or barriers.
    // Return true only on the edge that needs a fresh random access frame.
    fn set_video_paused(&self, paused: bool) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if paused && !s.presentation.video_paused {
            let epoch = s.media.media_epoch();
            s.media.reset_video(epoch);
        }
        let next = ViewerPresentation {
            video_paused: paused,
            ..s.presentation
        };
        let restored = s.presentation.replace(next);
        if paused || restored {
            s.awaiting_restore_idr = restored;
        }
        restored
    }

    fn push_video(&self, media_epoch: u64, frame: Frame) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed || s.presentation.video_paused || media_epoch != s.media.media_epoch() {
            return;
        }
        let scope = TrackScope {
            session: s.media.session(),
            epoch: media_epoch,
        };
        // The visibility edge already queued an explicit IDR request. Do
        // not turn in-flight deltas into additional sequence-gap requests.
        if s.awaiting_restore_idr && !frame.random_access {
            return;
        }
        let seq = frame.sequence;
        let is_idr = frame.random_access;
        let bytes = frame.data.len();
        let Ok(result) = s.media.push_video(VideoPacket {
            media: ScopedFrame { scope, frame },
            reconfigured: false,
        }) else {
            return;
        };
        s.awaiting_restore_idr = false;
        drop(s);
        if (result.dropped != 0 || result.request_keyframe)
            && crate::desktop_stream::diag_log::enabled()
        {
            crate::desktop_stream::diag_log::emit(
                "viewer-service",
                &format!(
                    "\"event\":\"ipc_drop\",\"epoch\":{},\"seq\":{},\"idr\":{},\"bytes\":{},\"dropped\":{},\"req_kf\":{}",
                    media_epoch, seq, is_idr, bytes, result.dropped, result.request_keyframe
                ),
            );
        }
        if result.request_keyframe {
            self.keyframe_needed.notify_one();
        }
        self.notify.notify_one();
    }

    fn close(&self, notice: ViewerCloseNotice) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(notice);
        self.notify.notify_one();
    }

    fn pop_next(&self) -> Option<NextViewerOut> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return Some(
                s.close_receipt
                    .take()
                    .map_or(NextViewerOut::Closed, NextViewerOut::Control),
            );
        }
        if let Some(msg) = s
            .video_reset
            .take()
            .or_else(|| s.audio_reset.take())
            .or_else(|| s.audio_state.take())
            .or_else(|| s.video_control.pop_front())
        {
            return Some(NextViewerOut::Control(msg));
        }
        if let Some(route) = s.pending_route.take() {
            let (kind, rtt_ms) = match route {
                Some((k, rtt)) => (Some(k), rtt),
                None => (None, None),
            };
            return Some(NextViewerOut::Control(
                UserViewerServerMessage::RouteUpdated { kind, rtt_ms },
            ));
        }
        if let Some(cursor) = s.cursor.take()
            && let Ok(frame) = encode_cursor_update(&AgentCursorUpdate {
                stream_id: 0,
                update: cursor,
            })
        {
            return Some(NextViewerOut::Frame(frame));
        }
        let pending = s.media.take_next()?;
        drop(s);
        Some(match pending.encode() {
            MediaOut::Audio(frame) | MediaOut::Video(frame) => NextViewerOut::Frame(frame),
        })
    }

    async fn run_writer<W>(self, mut write_half: W, cancel: CancellationToken)
    where
        W: AsyncWrite + Unpin,
    {
        loop {
            let notified = self.notify.notified();
            if let Some(item) = self.pop_next() {
                match item {
                    NextViewerOut::Closed => break,
                    NextViewerOut::Control(msg) => {
                        if write_json_frame_with_timeout(&mut write_half, &msg, WRITE_TIMEOUT)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    NextViewerOut::Frame(frame) => {
                        if write_frame_with_timeout(&mut write_half, &frame, WRITE_TIMEOUT)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = notified => {}
            }
        }
    }
}

// =============================================================================
// Client Side: UserControlClient (Conn #1) & UserViewerClient (Conn #2)
// =============================================================================

/// Only the single Conn #1 writer can open a body. Urgent control replies may
/// pass between chunks, but a second archive cannot interleave with the first.
async fn write_control_reply(
    writer: &mut (impl AsyncWrite + Unpin),
    message: UserControlServerMessage,
    urgent: &mut mpsc::Receiver<UserControlServerMessage>,
) -> Result<(), IpcError> {
    let UserControlServerMessage::Response {
        request_id,
        result: UserControlResponse::EncryptedBackup { envelope },
    } = message
    else {
        let result = write_json_frame_with_timeout(writer, &message, WRITE_TIMEOUT).await;
        // The bounded encoder rejects before writing any bytes. Keep the pipe
        // usable for the next request; never retry a partial write.
        if matches!(result, Err(IpcError::FrameTooLarge { .. }))
            && let UserControlServerMessage::Response { request_id, .. } = message
        {
            let reply = UserControlServerMessage::Response {
                request_id,
                result: UserControlResponse::Error {
                    message: "control response exceeds the IPC frame limit".into(),
                },
            };
            return write_json_frame_with_timeout(writer, &reply, WRITE_TIMEOUT).await;
        }
        return result;
    };
    let length = envelope.len() as u64;
    if !archive::valid_length(length) {
        return Err(IpcError::ProtocolViolation(
            "invalid node archive length".into(),
        ));
    }
    let header = UserControlServerMessage::Response {
        request_id,
        result: UserControlResponse::ArchiveReady { length },
    };
    write_json_frame_with_timeout(writer, &header, WRITE_TIMEOUT).await?;
    for chunk in archive::chunks(envelope.as_bytes()) {
        if let Ok(reply) = urgent.try_recv() {
            write_json_frame_with_timeout(writer, &reply, WRITE_TIMEOUT).await?;
        }
        archive::write_chunk(writer, chunk).await?;
    }
    Ok(())
}

// Keep waiters connection-local, but never restart IDs on a companion reconnect.
static NEXT_CONTROL_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
type ControlWaiters = Mutex<HashMap<u64, oneshot::Sender<ControlReply>>>;

/// Retire the ID on cancellation or timeout. The reader may already have
/// removed it, but a late reply can never be routed to a different request.
struct PendingRequest<'a> {
    request_id: u64,
    pending: &'a ControlWaiters,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.request_id);
    }
}

/// A host refusal is a valid reply, not a broken pipe or malformed frame.
#[derive(Debug, thiserror::Error)]
pub enum ControlAckError {
    #[error(transparent)]
    Ipc(#[from] IpcError),
    #[error("{code}: {message}")]
    Rejected { code: String, message: String },
    #[error("{0}")]
    Failed(String),
}

/// Only an explicit Ok acknowledges an input operation on Conn #1.
pub fn require_control_ack(response: UserControlResponse) -> Result<(), ControlAckError> {
    match response {
        UserControlResponse::Ok => Ok(()),
        UserControlResponse::CodedError { code, message } => {
            Err(ControlAckError::Rejected { code, message })
        }
        UserControlResponse::Error { message } => Err(ControlAckError::Failed(message)),
        _ => Err(IpcError::ProtocolViolation("expected control acknowledgement".into()).into()),
    }
}

// Only samples compete for capacity. The reader owns a permit for the
// terminal event from before Start is sent, even if the caller stops polling.
struct ThroughputMailbox {
    samples: mpsc::Sender<UserControlEvent>,
    finish: mpsc::OwnedPermit<UserControlEvent>,
}

#[derive(Default)]
struct ThroughputEvents {
    runs: Mutex<HashMap<(String, u64), ThroughputMailbox>>,
}

impl ThroughputEvents {
    fn deliver(&self, event: UserControlEvent) {
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        match &event {
            UserControlEvent::ThroughputSample { token, peer, .. } => {
                if let Some(mailbox) = runs.get(&(peer.clone(), *token)) {
                    let _ = mailbox.samples.try_send(event);
                }
            }
            UserControlEvent::ThroughputFinished { token, peer, .. } => {
                if let Some(mailbox) = runs.remove(&(peer.clone(), *token)) {
                    mailbox.finish.send(event);
                }
            }
        }
    }

    fn close(&self) {
        self.runs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Reserve a slot on the same FIFO as Acquire before sending it. Drop can then
/// retire even an unacknowledged open without spawning a task, blocking the
/// window thread, or letting Release overtake Acquire on the urgent lane.
#[cfg(any(windows, test))]
pub(crate) struct ViewerInputLease {
    token: u64,
    release: Option<mpsc::OwnedPermit<ControlWrite>>,
}

#[cfg(any(windows, test))]
impl Drop for ViewerInputLease {
    fn drop(&mut self) {
        if let Some(permit) = self.release.take() {
            permit.send(ControlWrite::Standard(UserControlEnvelope {
                request_id: self.token,
                request: UserControlRequest::ReleaseViewerInput { token: self.token },
            }));
        }
    }
}

/// Async Control RPC client connecting User Companion to Session 0 over Conn #1.
#[derive(Clone)]
pub struct UserControlClient {
    service_name: String,
    service_pid: u32,
    encrypted_recovery_export: bool,
    urgent_tx: mpsc::Sender<ControlWrite>,
    tx: mpsc::Sender<ControlWrite>,
    pending: Arc<ControlWaiters>,
    events: Arc<ThroughputEvents>,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
}

impl miocube_types::host_ipc::HostControl for UserControlClient {
    fn call(&self, request: UserControlRequest) -> miocube_types::host_ipc::HostControlCall<'_> {
        Box::pin(async move {
            UserControlClient::call(self, request)
                .await
                .map_err(Into::into)
        })
    }

    fn try_force_release_desktop_input(&self) -> bool {
        UserControlClient::try_force_release_desktop_input(self)
    }

    fn supports_encrypted_recovery_export(&self) -> bool {
        self.encrypted_recovery_export
    }

    fn elevated_service_name(&self) -> Option<&str> {
        Some(&self.service_name)
    }
}

impl UserControlClient {
    /// Connects Conn #1 over any async stream (for `tokio::io::duplex` tests
    /// or pre-authenticated streams).
    pub async fn connect_stream<S>(stream: S, pid: u32, session_id: u32) -> Result<Self, IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_stream_checked(stream, pid, session_id, None).await
    }

    async fn connect_stream_checked<S>(
        mut stream: S,
        pid: u32,
        session_id: u32,
        expected_service: Option<(&str, u32)>,
    ) -> Result<Self, IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let hello = ControlMessage::Hello {
            role: PipeRole::UserCompanion,
            pid,
            session_id,
            protocol_version: IPC_VERSION,
        };
        write_control_with_timeout(&mut stream, &hello, WRITE_TIMEOUT).await?;

        let mut reader = FrameReader::new();
        let (kind, payload) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            reader.read_zeroizing_frame_with_limit(&mut stream, MAX_HELLO_FRAME_BYTES),
        )
        .await
        .map_err(|_| IpcError::Timeout("UserCompanion Welcome handshake"))??;
        if kind != FrameKind::ControlJson {
            return Err(IpcError::UnknownFrameKind(kind as u8));
        }
        let UserCompanionWelcome {
            control,
            encrypted_recovery_export,
        } = serde_json::from_slice(&payload)?;
        drop(payload);
        let (service_name, service_pid) = match control {
            ControlMessage::Welcome {
                service_name,
                service_pid,
                protocol_version,
                ..
            } => {
                if protocol_version != IPC_VERSION {
                    return Err(IpcError::UnsupportedVersion(protocol_version));
                }
                if let Some((expected_name, expected_pid)) = expected_service
                    && (service_name != expected_name || service_pid != expected_pid)
                {
                    return Err(IpcError::UnauthorizedClient(format!(
                        "pipe Welcome identity mismatch: got ({service_name}, pid={service_pid}), expected ({expected_name}, pid={expected_pid})"
                    )));
                }
                (service_name, service_pid)
            }
            ControlMessage::Shutdown { reason } => {
                return Err(IpcError::UnauthorizedClient(
                    reason.unwrap_or_else(|| "rejected by service".to_owned()),
                ));
            }
            other => {
                return Err(IpcError::ProtocolViolation(format!(
                    "expected Welcome, got {other:?}"
                )));
            }
        };

        let (mut read_half, mut write_half) = tokio::io::split(stream);
        let (urgent_tx, mut urgent_rx) = mpsc::channel::<ControlWrite>(CONTROL_URGENT_CAPACITY);
        let (tx, mut rx) = mpsc::channel::<ControlWrite>(MAX_PENDING_USER_RPCS);
        let pending = Arc::new(ControlWaiters::default());
        let events = Arc::new(ThroughputEvents::default());
        let closed = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();

        let writer_cancel = cancel.clone();
        let writer_closed = Arc::clone(&closed);
        tokio::spawn(async move {
            loop {
                let env = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    urgent = urgent_rx.recv() => match urgent {
                        Some(env) => env,
                        None => break,
                    },
                    item = rx.recv() => match item {
                        Some(env) => env,
                        None => break,
                    },
                };
                tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    result = write_json_frame_with_timeout(&mut write_half, &env, WRITE_TIMEOUT) => {
                        if result.is_err() {
                            break;
                        }
                    }
                }
            }
            writer_closed.store(true, Ordering::Release);
            writer_cancel.cancel();
        });

        let reader_cancel = cancel.clone();
        let reader_closed = Arc::clone(&closed);
        let reader_pending = Arc::clone(&pending);
        let reader_events = events.clone();
        tokio::spawn(async move {
            let mut download: Option<(u64, archive::Receiver)> = None;
            loop {
                let raw = tokio::select! {
                    biased;
                    _ = reader_cancel.cancelled() => break,
                    res = reader.read_zeroizing_frame_with_limit(&mut read_half, MAX_FRAME_BYTES) => match res {
                        Ok(frame) => frame,
                        Err(_) => break,
                    },
                };
                let (request_id, result) = match raw.0 {
                    FrameKind::BinaryPayload => {
                        let Some((id, receiver)) = &mut download else {
                            break;
                        };
                        match receiver.push(&raw.1) {
                            Ok(None) => continue,
                            Err(_) => break,
                            Ok(Some(envelope)) => {
                                let id = *id;
                                download = None;
                                (
                                    id,
                                    ControlReply::Standard(UserControlResponse::EncryptedBackup {
                                        envelope,
                                    }),
                                )
                            }
                        }
                    }
                    FrameKind::ControlJson => {
                        match serde_json::from_slice::<UserControlServerMessage>(&raw.1) {
                            Ok(UserControlServerMessage::Response { request_id, result }) => {
                                if let UserControlResponse::ArchiveReady { length } = result {
                                    if download.is_some() {
                                        break;
                                    }
                                    let Ok(receiver) = archive::Receiver::new(length) else {
                                        break;
                                    };
                                    download = Some((request_id, receiver));
                                    continue;
                                }
                                if download.as_ref().is_some_and(|(id, _)| *id == request_id) {
                                    break;
                                }
                                (request_id, ControlReply::Standard(result))
                            }
                            Ok(UserControlServerMessage::Event { event }) => {
                                reader_events.deliver(event);
                                continue;
                            }
                            Err(_) => {
                                let Ok(reply) = serde_json::from_slice::<SessionResponse>(&raw.1)
                                else {
                                    break;
                                };
                                if download
                                    .as_ref()
                                    .is_some_and(|(id, _)| *id == reply.request_id)
                                {
                                    break;
                                }
                                (reply.request_id, ControlReply::Session(reply.session))
                            }
                        }
                    }
                };
                if let Some(waiter) = reader_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request_id)
                {
                    let _ = waiter.send(result);
                }
            }
            reader_closed.store(true, Ordering::Release);
            reader_cancel.cancel();
            reader_events.close();
            let mut map = reader_pending.lock().unwrap_or_else(|e| e.into_inner());
            map.clear();
        });

        Ok(Self {
            service_name,
            service_pid,
            encrypted_recovery_export,
            urgent_tx,
            tx,
            pending,
            events,
            closed,
            cancel,
        })
    }

    /// Connects to the Windows User Pipe after authenticating that the pipe
    /// server's OS PID matches the running SCM service's `dwProcessId`.
    #[cfg(windows)]
    pub async fn connect_named_pipe(pipe_name: &str, service_name: &str) -> Result<Self, IpcError> {
        Self::connect_named_pipe_with_timeout(pipe_name, service_name, Duration::from_secs(3)).await
    }

    /// The timeout covers SCM checks, pipe retries and the Hello/Welcome exchange.
    /// Connects to the Windows User Pipe after authenticating
    /// `GetNamedPipeServerProcessId` against SCM `QueryServiceStatusEx`.
    #[cfg(windows)]
    pub async fn connect_named_pipe_with_timeout(
        pipe_name: &str,
        service_name: &str,
        timeout: Duration,
    ) -> Result<Self, IpcError> {
        use super::ipc::{ServicePipeConnectError, connect_verified_service_pipe};

        let deadline = tokio::time::Instant::now() + timeout;
        let verified = tokio::time::timeout_at(
            deadline,
            connect_verified_service_pipe(service_name, pipe_name, timeout),
        )
        .await
        .map_err(|_| IpcError::Timeout("control pipe connection"))?;
        let (pipe, expected_pid) = verified.map_err(|error| match error {
                ServicePipeConnectError::NotRunning(status) => IpcError::UnauthorizedClient(format!(
                    "service {service_name} is not active in SCM ({status:?}); refusing unauthenticated pipe"
                )),
                ServicePipeConnectError::Pipe(err) => err,
                ServicePipeConnectError::Changed { expected_pid, status } => IpcError::UnauthorizedClient(format!(
                    "service {service_name} state changed during pipe connect (expected Running pid={expected_pid}, now {status:?})"
                )),
            })?;
        let pid = std::process::id();
        let session_id = current_windows_session_id().unwrap_or(0);
        tokio::time::timeout_at(
            deadline,
            Self::connect_stream_checked(pipe, pid, session_id, Some((service_name, expected_pid))),
        )
        .await
        .map_err(|_| IpcError::Timeout("control pipe handshake"))?
    }

    /// Dispatches a single allowlisted Admin request over an already-connected
    /// `PipeRole::UserElevatedControl` stream without evicting any active
    /// `UserCompanion` Conn #1 session.
    pub async fn call_elevated_once_stream<S>(
        mut stream: S,
        pid: u32,
        session_id: u32,
        expected_service: Option<(&str, u32)>,
        request: UserControlRequest,
    ) -> Result<UserControlResponse, IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let hello = ControlMessage::Hello {
            role: PipeRole::UserElevatedControl,
            pid,
            session_id,
            protocol_version: IPC_VERSION,
        };
        write_control_with_timeout(&mut stream, &hello, WRITE_TIMEOUT).await?;

        let mut reader = FrameReader::new();
        let (kind, payload) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            reader.read_zeroizing_frame_with_limit(&mut stream, MAX_HELLO_FRAME_BYTES),
        )
        .await
        .map_err(|_| IpcError::Timeout("UserElevatedControl Welcome handshake"))??;
        if kind != FrameKind::ControlJson {
            return Err(IpcError::UnknownFrameKind(kind as u8));
        }
        let UserCompanionWelcome { control, .. } = serde_json::from_slice(&payload)?;
        drop(payload);
        match control {
            ControlMessage::Welcome {
                service_name,
                service_pid,
                protocol_version,
                ..
            } => {
                if protocol_version != IPC_VERSION {
                    return Err(IpcError::UnsupportedVersion(protocol_version));
                }
                if let Some((expected_name, expected_pid)) = expected_service
                    && (service_name != expected_name || service_pid != expected_pid)
                {
                    return Err(IpcError::UnauthorizedClient(format!(
                        "pipe Welcome identity mismatch: got ({service_name}, pid={service_pid}), expected ({expected_name}, pid={expected_pid})"
                    )));
                }
            }
            ControlMessage::Shutdown { reason } => {
                return Err(IpcError::UnauthorizedClient(
                    reason.unwrap_or_else(|| "rejected by service".to_owned()),
                ));
            }
            other => {
                return Err(IpcError::ProtocolViolation(format!(
                    "expected Welcome, got {other:?}"
                )));
            }
        }

        let env = ControlWrite::Standard(UserControlEnvelope {
            request_id: 1,
            request,
        });
        write_json_frame_with_timeout(&mut stream, &env, WRITE_TIMEOUT).await?;

        let mut download: Option<archive::Receiver> = None;
        loop {
            let (kind, payload) = tokio::time::timeout(
                super::elevated_control::ELEVATED_RPC_TIMEOUT,
                reader.read_zeroizing_frame_with_limit(&mut stream, MAX_FRAME_BYTES),
            )
            .await
            .map_err(|_| IpcError::Timeout("UserElevatedControl response"))??;
            match kind {
                FrameKind::BinaryPayload => {
                    let Some(receiver) = &mut download else {
                        return Err(IpcError::ProtocolViolation(
                            "unexpected binary frame on UserElevatedControl".to_owned(),
                        ));
                    };
                    if let Some(envelope) = receiver.push(&payload).map_err(|err| {
                        IpcError::ProtocolViolation(format!("invalid archive frame: {err}"))
                    })? {
                        return Ok(UserControlResponse::EncryptedBackup { envelope });
                    }
                }
                FrameKind::ControlJson => {
                    let msg: UserControlServerMessage = serde_json::from_slice(&payload)?;
                    match msg {
                        UserControlServerMessage::Response {
                            request_id: 1,
                            result: UserControlResponse::ArchiveReady { length },
                        } => {
                            if download.is_some() {
                                return Err(IpcError::ProtocolViolation(
                                    "duplicate archive start on UserElevatedControl".to_owned(),
                                ));
                            }
                            download = Some(archive::Receiver::new(length).map_err(|err| {
                                IpcError::ProtocolViolation(format!("invalid archive start: {err}"))
                            })?);
                        }
                        UserControlServerMessage::Response {
                            request_id: 1,
                            result,
                        } => return Ok(result),
                        other => {
                            return Err(IpcError::ProtocolViolation(format!(
                                "unexpected UserElevatedControl reply: {other:?}"
                            )));
                        }
                    }
                }
            }
        }
    }

    /// Production Windows Named Pipe one-shot elevated Admin call.
    #[cfg(windows)]
    pub async fn call_elevated_once_named_pipe(
        service_name: &str,
        request: UserControlRequest,
    ) -> Result<UserControlResponse, IpcError> {
        use super::ipc::{ServicePipeConnectError, connect_verified_service_pipe};

        super::config::validate_service_name(service_name).map_err(IpcError::ProtocolViolation)?;
        let pipe_name = miocube_types::host_ipc::ServicePipe::User.path(service_name);
        let timeout = Duration::from_secs(5);
        let (pipe, expected_pid) = connect_verified_service_pipe(service_name, &pipe_name, timeout)
            .await
            .map_err(|error| match error {
                ServicePipeConnectError::NotRunning(status) => IpcError::UnauthorizedClient(format!(
                    "service {service_name} is not active in SCM ({status:?}); refusing unauthenticated pipe"
                )),
                ServicePipeConnectError::Pipe(err) => err,
                ServicePipeConnectError::Changed {
                    expected_pid,
                    status,
                } => IpcError::UnauthorizedClient(format!(
                    "service {service_name} state changed during pipe connect (expected Running pid={expected_pid}, now {status:?})"
                )),
            })?;
        let pid = std::process::id();
        let session_id = current_windows_session_id().unwrap_or(0);
        Self::call_elevated_once_stream(
            pipe,
            pid,
            session_id,
            Some((service_name, expected_pid)),
            request,
        )
        .await
    }

    /// Dispatches a single allowlisted Admin `SessionRequest` (`Device`) over
    /// `PipeRole::UserElevatedControl` without evicting Conn #1.
    pub async fn call_elevated_session_once_stream<S>(
        mut stream: S,
        pid: u32,
        session_id: u32,
        expected_service: Option<(&str, u32)>,
        session: SessionRequest,
    ) -> Result<SessionReply, ControlAckError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let hello = ControlMessage::Hello {
            role: PipeRole::UserElevatedControl,
            pid,
            session_id,
            protocol_version: IPC_VERSION,
        };
        write_control_with_timeout(&mut stream, &hello, WRITE_TIMEOUT).await?;

        let mut reader = FrameReader::new();
        let (kind, payload) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            reader.read_zeroizing_frame_with_limit(&mut stream, MAX_HELLO_FRAME_BYTES),
        )
        .await
        .map_err(|_| IpcError::Timeout("UserElevatedControl Welcome handshake"))??;
        if kind != FrameKind::ControlJson {
            return Err(IpcError::ProtocolViolation(
                "expected ControlJson Welcome on UserElevatedControl".to_owned(),
            )
            .into());
        }
        let UserCompanionWelcome { control, .. } =
            serde_json::from_slice(&payload).map_err(IpcError::from)?;
        drop(payload);
        match control {
            ControlMessage::Welcome {
                service_name,
                service_pid,
                protocol_version,
                ..
            } => {
                if protocol_version != IPC_VERSION {
                    return Err(IpcError::UnsupportedVersion(protocol_version).into());
                }
                if let Some((expected_name, expected_pid)) = expected_service
                    && (service_name != expected_name || service_pid != expected_pid)
                {
                    return Err(IpcError::UnauthorizedClient(format!(
                        "pipe Welcome identity mismatch: got ({service_name}, pid={service_pid}), expected ({expected_name}, pid={expected_pid})"
                    ))
                    .into());
                }
            }
            ControlMessage::Shutdown { reason } => {
                return Err(IpcError::UnauthorizedClient(
                    reason.unwrap_or_else(|| "rejected by service".to_owned()),
                )
                .into());
            }
            other => {
                return Err(IpcError::ProtocolViolation(format!(
                    "expected Welcome, got {other:?}"
                ))
                .into());
            }
        }

        let env = ControlWrite::Session(SessionEnvelope {
            request_id: 1,
            session,
        });
        write_json_frame_with_timeout(&mut stream, &env, WRITE_TIMEOUT).await?;

        let (kind, payload) = tokio::time::timeout(
            super::elevated_control::ELEVATED_RPC_TIMEOUT,
            reader.read_zeroizing_frame_with_limit(&mut stream, MAX_FRAME_BYTES),
        )
        .await
        .map_err(|_| IpcError::Timeout("UserElevatedControl session response"))??;
        if kind != FrameKind::ControlJson {
            return Err(IpcError::ProtocolViolation(
                "unexpected binary frame on UserElevatedControl session".to_owned(),
            )
            .into());
        }
        if let Ok(reply) = serde_json::from_slice::<SessionResponse>(&payload) {
            if reply.request_id == 1 {
                return Ok(reply.session);
            }
        }
        let msg: UserControlServerMessage =
            serde_json::from_slice(&payload).map_err(IpcError::from)?;
        match msg {
            UserControlServerMessage::Response {
                request_id: 1,
                result: UserControlResponse::CodedError { code, message },
            } => Err(ControlAckError::Rejected { code, message }),
            UserControlServerMessage::Response {
                request_id: 1,
                result: UserControlResponse::Error { message },
            } => Err(ControlAckError::Failed(message)),
            other => Err(IpcError::ProtocolViolation(format!(
                "unexpected UserElevatedControl session reply: {other:?}"
            ))
            .into()),
        }
    }

    /// Production Windows Named Pipe one-shot elevated `SessionRequest` call.
    #[cfg(windows)]
    pub async fn call_elevated_session_once_named_pipe(
        service_name: &str,
        session: SessionRequest,
    ) -> Result<SessionReply, ControlAckError> {
        use super::ipc::{ServicePipeConnectError, connect_verified_service_pipe};

        super::config::validate_service_name(service_name).map_err(IpcError::ProtocolViolation)?;
        let pipe_name = miocube_types::host_ipc::ServicePipe::User.path(service_name);
        let timeout = Duration::from_secs(5);
        let (pipe, expected_pid) = connect_verified_service_pipe(service_name, &pipe_name, timeout)
            .await
            .map_err(|error| match error {
                ServicePipeConnectError::NotRunning(status) => IpcError::UnauthorizedClient(format!(
                    "service {service_name} is not active in SCM ({status:?}); refusing unauthenticated pipe"
                )),
                ServicePipeConnectError::Pipe(err) => err,
                ServicePipeConnectError::Changed {
                    expected_pid,
                    status,
                } => IpcError::UnauthorizedClient(format!(
                    "service {service_name} state changed during pipe connect (expected Running pid={expected_pid}, now {status:?})"
                )),
            })?;
        let pid = std::process::id();
        let session_id = current_windows_session_id().unwrap_or(0);
        Self::call_elevated_session_once_stream(
            pipe,
            pid,
            session_id,
            Some((service_name, expected_pid)),
            session,
        )
        .await
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    pub fn service_pid(&self) -> u32 {
        self.service_pid
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Register before Start. A closed receiver without a finish means the
    /// control connection was lost.
    pub fn subscribe_throughput(
        &self,
        peer: &str,
        token: u64,
    ) -> Result<mpsc::Receiver<UserControlEvent>, IpcError> {
        let mut runs = self.events.runs.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_closed() {
            return Err(IpcError::Io(io::ErrorKind::BrokenPipe.into()));
        }
        runs.retain(|_, mailbox| !mailbox.samples.is_closed());
        let key = (peer.to_owned(), token);
        if runs.contains_key(&key) {
            return Err(IpcError::ProtocolViolation(
                "duplicate throughput waiter".into(),
            ));
        }
        let (samples, rx) = mpsc::channel(USER_CONTROL_EVENT_CAPACITY + 1);
        let finish = samples.clone().try_reserve_owned().expect("new mailbox");
        runs.insert(key, ThroughputMailbox { samples, finish });
        Ok(rx)
    }

    /// Non-blocking fire-and-forget enqueue for emergency `ForceReleaseDesktopInput`
    /// over the dedicated urgent lane (independent of ordinary RPC backpressure).
    pub fn try_force_release_desktop_input(&self) -> bool {
        if self.is_closed() {
            return false;
        }
        let request_id = NEXT_CONTROL_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        self.urgent_tx
            .try_send(ControlWrite::Standard(UserControlEnvelope {
                request_id,
                request: UserControlRequest::ForceReleaseDesktopInput,
            }))
            .is_ok()
    }

    /// Unlike `try_force_release_desktop_input`, require the host's acknowledgement.
    pub async fn force_release_desktop_input(&self) -> Result<(), ControlAckError> {
        let response = self
            .call(UserControlRequest::ForceReleaseDesktopInput)
            .await?;
        require_control_ack(response)
    }

    pub async fn call(&self, request: UserControlRequest) -> Result<UserControlResponse, IpcError> {
        self.exchange(request, tokio::time::Instant::now()).await
    }

    async fn exchange(
        &self,
        request: UserControlRequest,
        started: tokio::time::Instant,
    ) -> Result<UserControlResponse, IpcError> {
        if matches!(request, UserControlRequest::ExportRecoveryCard { .. })
            && !self.encrypted_recovery_export
        {
            return Err(IpcError::ProtocolViolation(
                RECOVERY_EXPORT_UPGRADE_REQUIRED.to_owned(),
            ));
        }
        let urgent = matches!(request, UserControlRequest::ForceReleaseDesktopInput);
        match self
            .send_request(started, urgent, |request_id| {
                ControlWrite::Standard(UserControlEnvelope {
                    request_id,
                    request,
                })
            })
            .await?
        {
            ControlReply::Standard(reply) => Ok(reply),
            ControlReply::Session(_) => Err(IpcError::ProtocolViolation(
                "unexpected session reply".into(),
            )),
        }
    }

    pub async fn session(&self, session: SessionRequest) -> Result<SessionReply, ControlAckError> {
        match self
            .send_request(tokio::time::Instant::now(), false, |request_id| {
                ControlWrite::Session(SessionEnvelope {
                    request_id,
                    session,
                })
            })
            .await?
        {
            ControlReply::Session(reply) => Ok(reply),
            ControlReply::Standard(response) => {
                require_control_ack(response)?;
                Err(IpcError::ProtocolViolation("missing session reply".into()).into())
            }
        }
    }

    async fn send_request(
        &self,
        started: tokio::time::Instant,
        urgent: bool,
        build: impl FnOnce(u64) -> ControlWrite,
    ) -> Result<ControlReply, IpcError> {
        let (lane, budget, operation) = if urgent {
            (
                &self.urgent_tx,
                CONTROL_URGENT_TIMEOUT,
                "urgent force release",
            )
        } else {
            (&self.tx, CONTROL_RPC_TIMEOUT, "user control RPC")
        };
        tokio::time::timeout_at(started + budget, async {
            // Wait for admission before allocating a waiter. Once admitted, publish
            // the ID before the writer can see the envelope.
            let permit = lane.reserve().await.map_err(|_| {
                IpcError::Io(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "user control pipe writer closed",
                ))
            })?;
            let request_id = NEXT_CONTROL_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
            let (reply_tx, reply_rx) = oneshot::channel();
            {
                let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                if self.is_closed() {
                    return Err(IpcError::Io(io::ErrorKind::BrokenPipe.into()));
                }
                if !urgent && map.len() >= MAX_PENDING_USER_RPCS {
                    return Err(IpcError::Io(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "too many pending user control RPCs",
                    )));
                }
                map.insert(request_id, reply_tx);
            }
            let _pending = PendingRequest {
                request_id,
                pending: &self.pending,
            };
            permit.send(build(request_id));
            reply_rx.await.map_err(|_| {
                IpcError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "user control pipe disconnected before response; outcome unknown",
                ))
            })
        })
        .await
        .map_err(|_| IpcError::Timeout(operation))?
    }

    #[cfg(any(windows, test))]
    pub(crate) async fn acquire_viewer_input(
        &self,
        peer: [u8; 32],
    ) -> Result<ViewerInputLease, ControlAckError> {
        let started = tokio::time::Instant::now();
        let release = tokio::time::timeout_at(
            started + CONTROL_RPC_TIMEOUT,
            self.tx.clone().reserve_owned(),
        )
        .await
        .map_err(|_| IpcError::Timeout("viewer input release reservation"))?
        .map_err(|_| IpcError::Io(io::ErrorKind::BrokenPipe.into()))?;
        // The reserved release request ID also identifies this window on Conn #1.
        let token = NEXT_CONTROL_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        let lease = ViewerInputLease {
            token,
            release: Some(release),
        };
        let request = UserControlRequest::AcquireViewerInput {
            peer: miocube_types::NodeId::from_bytes(peer),
            token,
        };
        require_control_ack(self.exchange(request, started).await?)?;
        Ok(lease)
    }

    /// A sibling pipe is scoped to this exact Conn #1 session.
    #[cfg(windows)]
    pub fn session_cancellation(&self) -> CancellationToken {
        self.cancel.child_token()
    }

    /// Explicitly shuts down Conn #1 immediately (cancelling reader/writer so
    /// the pipe closes and Session 0 releases the `UserCompanion` lease)
    /// without stopping the Session 0 service.
    pub fn disconnect(&self) {
        self.closed.store(true, Ordering::Release);
        self.cancel.cancel();
        self.events.close();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Client handle for a dedicated Conn #2 (`PipeRole::UserViewer`) media proxy session.
pub struct UserViewerClient {
    info: UserViewerOpenInfo,
    video: ProxyViewerVideo,
    input: ProxyViewerInput,
    audio: ProxyAudioReceiver,
    route_rx: watch::Receiver<Option<(MemberPathKind, Option<u64>)>>,
}

const MAX_PROXY_VIDEO_NOTICES: usize = 256;
const MAX_PROXY_AUDIO_FRAMES: usize = 32;

struct ProxyMediaInboxState {
    closed: bool,
    terminal: Option<io::Error>,
    reset: Option<ViewerMediaEvent>,
    notices: VecDeque<ViewerMediaEvent>,
    cursor: Option<CursorUpdate>,
    video: VideoQueue,
}

struct ProxyMediaInbox {
    state: Mutex<ProxyMediaInboxState>,
    notify: Notify,
}

impl ProxyMediaInbox {
    fn new(session: SessionScope, initial_epoch: u64) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ProxyMediaInboxState {
                closed: false,
                terminal: None,
                reset: None,
                notices: VecDeque::new(),
                cursor: None,
                video: VideoQueue::new(session, initial_epoch, 64),
            }),
            notify: Notify::new(),
        })
    }

    fn push_control(&self, event: ViewerMediaEvent) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        if let ViewerMediaEvent::EpochReset { media_epoch, .. } = &event {
            if !s.video.reset(*media_epoch) {
                return;
            }
            s.notices.retain(|pending| {
                !matches!(pending, ViewerMediaEvent::SequenceGap { media_epoch: epoch, .. }
                    if epoch < media_epoch)
            });
            s.reset = Some(event);
        } else {
            push_viewer_notice(&mut s.notices, MAX_PROXY_VIDEO_NOTICES, event);
        }
        drop(s);
        self.notify.notify_one();
    }

    fn push_cursor(&self, update: CursorUpdate) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        match &mut s.cursor {
            Some(prev) => prev.merge(update),
            None => s.cursor = Some(update),
        }
        drop(s);
        self.notify.notify_one();
    }

    fn push_video(&self, packet: VideoPacket) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return false;
        }
        let outcome = s.video.push(packet);
        drop(s);
        self.notify.notify_one();
        outcome.request_keyframe
    }

    fn push_terminal_err(&self, err: io::Error) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.closed {
            s.terminal = Some(err);
            s.closed = true;
            s.video.clear();
            s.cursor = None;
            s.reset = None;
            s.notices.clear();
        }
        drop(s);
        self.notify.notify_one();
    }

    fn close(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.closed = true;
        s.video.clear();
        s.cursor = None;
        drop(s);
        self.notify.notify_one();
    }

    fn pop_next(&self) -> Option<io::Result<ViewerMediaEvent>> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = s.terminal.take() {
            return Some(Err(err));
        }
        if s.closed {
            return Some(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "viewer media proxy closed",
            )));
        }
        if let Some(event) = s.reset.take().or_else(|| s.notices.pop_front()) {
            return Some(Ok(event));
        }
        if let Some(cursor) = s.cursor.take() {
            return Some(Ok(ViewerMediaEvent::Cursor(cursor)));
        }
        s.video.pop().map(|video| {
            let ScopedFrame { scope, frame } = video.media;
            Ok(ViewerMediaEvent::Frame {
                media_epoch: scope.epoch,
                frame,
            })
        })
    }
}

/// Video & control event receiver on the User Companion side of Conn #2.
pub struct ProxyViewerVideo {
    inbox: Arc<ProxyMediaInbox>,
    current_epoch: Arc<AtomicU64>,
    terminal_issue: Arc<Mutex<Option<(StreamIssue, String)>>>,
}

impl ProxyViewerVideo {
    pub fn current_media_epoch(&self) -> u64 {
        self.current_epoch.load(Ordering::Acquire)
    }

    pub async fn next_event(&mut self) -> io::Result<ViewerMediaEvent> {
        loop {
            let notified = self.inbox.notify.notified();
            if let Some(item) = self.inbox.pop_next() {
                match item {
                    Ok(event) => {
                        if let ViewerMediaEvent::EpochReset { media_epoch, .. } = &event {
                            self.current_epoch.store(*media_epoch, Ordering::Release);
                        }
                        return Ok(event);
                    }
                    Err(err) => {
                        if crate::desktop_stream::terminal_stream_issue_from_io(&err).is_none()
                            && let Some((issue, detail)) = self
                                .terminal_issue
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone()
                        {
                            return Err(crate::desktop_stream::issue_to_io(issue, detail));
                        }
                        return Err(err);
                    }
                }
            }
            notified.await;
        }
    }
}

struct ProxyAudioInboxState {
    closed: bool,
    epoch: u64,
    reset: Option<ViewerAudioEvent>,
    host_state: Option<ViewerAudioEvent>,
    frames: VecDeque<(std::time::Instant, ScopedFrame<AudioFrame>)>,
    discontinuity: bool,
}

/// Audio has its own lifecycle slots; a stalled audio consumer cannot stall
/// the reader, and a delayed reset always precedes new-epoch frames.
struct ProxyAudioInbox {
    state: Mutex<ProxyAudioInboxState>,
    ready: Notify,
}

impl ProxyAudioInbox {
    fn new(epoch: u64) -> Self {
        Self {
            state: Mutex::new(ProxyAudioInboxState {
                closed: false,
                epoch,
                reset: None,
                host_state: None,
                frames: VecDeque::new(),
                discontinuity: false,
            }),
            ready: Notify::new(),
        }
    }

    fn reset(&self, epoch: u64, event: ViewerAudioEvent) {
        let mut state = self.state.lock().unwrap();
        if state.closed || epoch <= state.epoch {
            return;
        }
        state.epoch = epoch;
        state.frames.clear();
        state.discontinuity = false;
        state.reset = Some(event);
        drop(state);
        self.ready.notify_one();
    }

    fn update_host_state(&self, event: ViewerAudioEvent) {
        let mut state = self.state.lock().unwrap();
        if !state.closed {
            state.host_state = Some(event);
            drop(state);
            self.ready.notify_one();
        }
    }

    fn push(&self, packet: ScopedFrame<AudioFrame>) {
        let received = std::time::Instant::now();
        let mut state = self.state.lock().unwrap();
        if state.closed || packet.scope.epoch != state.epoch {
            return;
        }
        if state.frames.len() == MAX_PROXY_AUDIO_FRAMES {
            state.frames.pop_front();
            state.discontinuity = true;
        }
        state.frames.push_back((received, packet));
        drop(state);
        self.ready.notify_one();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.frames.clear();
        state.host_state = None;
        state.reset = None;
        drop(state);
        self.ready.notify_one();
    }

    async fn next(&self) -> Option<AudioIn<ViewerAudioEvent>> {
        loop {
            let ready = self.ready.notified();
            {
                let mut state = self.state.lock().unwrap();
                if state.closed {
                    return None;
                }
                if let Some(event) = state.reset.take().or_else(|| state.host_state.take()) {
                    return Some(AudioIn::Control(event));
                }
                while let Some((at, mut packet)) = state.frames.pop_front() {
                    if at.elapsed() >= crate::desktop_stream::DEFAULT_AUDIO_BACKLOG_BUDGET {
                        state.discontinuity = true;
                        continue;
                    }
                    if std::mem::take(&mut state.discontinuity) {
                        packet.frame.flags |= crate::desktop_stream_wire::AUDIO_FLAG_DISCONTINUITY;
                    }
                    return Some(AudioIn::Frame(packet));
                }
            }
            ready.await;
        }
    }
}

/// Audio event receiver on the User Companion side of Conn #2 (API-compatible
/// with `AudioStreamReceiver` for `windows_audio_player::spawn_viewer_audio`).
pub struct ProxyAudioReceiver {
    inbox: Arc<ProxyAudioInbox>,
    active_epoch: Arc<AtomicU64>,
    host_state: Arc<Mutex<AudioHostState>>,
    host_muted: Arc<AtomicBool>,
}

impl ProxyAudioReceiver {
    pub fn active_epoch(&self) -> u64 {
        self.active_epoch.load(Ordering::Acquire)
    }

    pub fn host_state(&self) -> AudioHostState {
        *self.host_state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn host_muted(&self) -> bool {
        self.host_muted.load(Ordering::Acquire)
    }

    pub async fn next_event(&mut self) -> io::Result<ViewerAudioEvent> {
        match self.inbox.next().await {
            Some(AudioIn::Control(event)) => {
                match &event {
                    ViewerAudioEvent::EpochReset { audio_epoch, .. } => {
                        self.active_epoch.store(*audio_epoch, Ordering::Release);
                    }
                    ViewerAudioEvent::StateChanged { state, host_muted } => {
                        *self.host_state.lock().unwrap_or_else(|e| e.into_inner()) = *state;
                        self.host_muted.store(*host_muted, Ordering::Release);
                    }
                    ViewerAudioEvent::Frame { .. } => {}
                }
                Ok(event)
            }
            Some(AudioIn::Frame(packet)) => Ok(ViewerAudioEvent::Frame {
                audio_epoch: packet.scope.epoch,
                frame: packet.frame,
            }),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "viewer audio proxy closed",
            )),
        }
    }
}

// Each pipe direction has a single producer. Only the unconsumed queue
// tail can change, and every non-pointer command seals the preceding slot.
enum QueuedCommand<T> {
    Ordered(T),
    Pointer(Arc<Mutex<Option<T>>>),
}

impl<T> QueuedCommand<T> {
    fn take(self) -> T {
        match self {
            Self::Ordered(cmd) => cmd,
            Self::Pointer(slot) => slot.lock().unwrap().take().expect("single consumer"),
        }
    }
}

struct PointerTail<T>(Option<(u64, Arc<Mutex<Option<T>>>)>);

impl<T> PointerTail<T> {
    fn queue(&mut self, generation: Option<u64>, cmd: T) -> Option<QueuedCommand<T>> {
        let Some(generation) = generation else {
            self.0 = None;
            return Some(QueuedCommand::Ordered(cmd));
        };
        if let Some((previous, slot)) = &self.0
            && generation == *previous
            && let Some(pending) = slot.lock().unwrap().as_mut()
        {
            *pending = cmd;
            return None;
        }
        let slot = Arc::new(Mutex::new(Some(cmd)));
        self.0 = Some((generation, slot.clone()));
        Some(QueuedCommand::Pointer(slot))
    }
}

/// Control & input sender on the User Companion side of Conn #2 (API-compatible
/// with `ViewerInput` for `windows_player::play_attempt`).
pub struct ProxyViewerInput {
    pub capabilities: InputCapabilities,
    current_epoch: Arc<AtomicU64>,
    tx: mpsc::Sender<QueuedCommand<ViewerCommandEnvelope>>,
    tail: PointerTail<ViewerCommandEnvelope>,
    submitted: Option<u64>,
    close_receipt: Option<oneshot::Receiver<Option<String>>>,
    cancel: CancellationToken,
    terminal_issue: Arc<Mutex<Option<(StreamIssue, String)>>>,
}

impl ProxyViewerInput {
    fn closed_error(&self) -> io::Error {
        if let Some((issue, detail)) = self
            .terminal_issue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return crate::desktop_stream::issue_to_io(issue, detail);
        }
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            "viewer proxy input channel closed",
        )
    }

    async fn send_msg(&mut self, msg: UserViewerClientMessage) -> io::Result<()> {
        self.enqueue(msg, None).await
    }

    async fn enqueue(
        &mut self,
        msg: UserViewerClientMessage,
        video_paused: Option<bool>,
    ) -> io::Result<()> {
        if self.tx.is_closed() || self.cancel.is_cancelled() {
            return Err(self.closed_error());
        }
        let msg = ViewerCommandEnvelope {
            video_paused,
            geometry_generation: self.current_epoch.load(Ordering::Acquire),
            request: msg,
        };
        let pointer = matches!(
            msg.request,
            UserViewerClientMessage::Input {
                event: ViewerEvent::Pointer { .. },
            }
        )
        .then_some(msg.geometry_generation);
        let Some(queued) = self.tail.queue(pointer, msg) else {
            return Ok(());
        };
        // If a capacity wait is cancelled the next move must not update a
        // slot which was never queued.
        let tail = self.tail.0.take();
        self.tx.send(queued).await.map_err(|_| self.closed_error())?;
        self.tail.0 = tail;
        Ok(())
    }

    /// Invoke on minimize/restore, not on ordinary focus changes. Legacy
    /// proxies still see a release or an explicit keyframe request.
    pub async fn set_video_paused(&mut self, paused: bool) -> io::Result<()> {
        let request = if paused {
            UserViewerClientMessage::Input {
                event: ViewerEvent::ReleaseInput,
            }
        } else {
            UserViewerClientMessage::RequestKeyframe {
                media_epoch: self.current_epoch.load(Ordering::Acquire),
                reason: KeyframeReason::Explicit,
            }
        };
        self.enqueue(request, Some(paused)).await?;
        self.submitted = None;
        Ok(())
    }

    pub async fn send(&mut self, event: ViewerEvent) -> io::Result<()> {
        let next = match &event {
            ViewerEvent::Presented { media_epoch, .. } => {
                if *media_epoch != self.current_epoch.load(Ordering::Acquire) {
                    return Ok(());
                }
                Some(*media_epoch)
            }
            ViewerEvent::ReleaseInput | ViewerEvent::SendCtrlAltDel => None,
            _ => self.submitted,
        };
        self.send_msg(UserViewerClientMessage::Input { event })
            .await?;
        self.submitted = next;
        Ok(())
    }

    /// PresentationRetry owns timing. Queue admission cannot prove a grant.
    pub fn readiness(&self) -> crate::desktop_stream::InputReadiness {
        use crate::desktop_stream::InputReadiness;
        if self.submitted == Some(self.current_epoch.load(Ordering::Acquire))
            && !self.cancel.is_cancelled()
            && !self.tx.is_closed()
        {
            InputReadiness::Submitted
        } else {
            InputReadiness::Released
        }
    }

    pub async fn update_settings(&mut self, settings: StreamSettings) -> io::Result<()> {
        self.send_msg(UserViewerClientMessage::UpdateSettings { settings })
            .await
    }

    pub async fn set_audio_enabled(&mut self, enabled: bool) -> io::Result<()> {
        self.send_msg(UserViewerClientMessage::SetAudioEnabled { enabled })
            .await
    }

    pub async fn request_keyframe(
        &mut self,
        media_epoch: u64,
        reason: KeyframeReason,
    ) -> io::Result<()> {
        self.send_msg(UserViewerClientMessage::RequestKeyframe {
            media_epoch,
            reason,
        })
        .await
    }

    /// Flushes held-key releases and waits for the server's receipt of `Close`
    /// before cancelling the transport. Cancellation also runs on timeout.
    pub(crate) async fn release_and_finish(&mut self, held: &HeldControls) -> io::Result<()> {
        let Some(receipt) = self.close_receipt.take() else {
            return Ok(());
        };
        let _cancel_on_drop = self.cancel.clone().drop_guard();
        tokio::time::timeout(VIEWER_CLOSE_ROUND_TRIP_TIMEOUT, async {
            for event in held.releases() {
                self.send(event).await?;
            }
            self.send(ViewerEvent::ReleaseInput).await?;
            self.send_msg(UserViewerClientMessage::Close).await?;
            match receipt.await {
                Ok(None) => Ok(()),
                Ok(Some(reason)) => Err(io::Error::new(io::ErrorKind::ConnectionReset, reason)),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "viewer pipe closed without a close receipt",
                )),
            }
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "viewer close receipt timed out"))?
    }

    /// Abruptly cancels and drops the underlying pipe transport without sending
    /// `Close` or `ReleaseInput` (used by tests to simulate a companion crash).
    pub fn abort_transport(&self) {
        self.cancel.cancel();
    }
}

impl Drop for ProxyViewerInput {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl UserViewerClient {
    pub async fn open_stream<S>(
        stream: S,
        pid: u32,
        session_id: u32,
        peer: String,
        settings: StreamSettings,
    ) -> Result<Self, UserViewerOpenFailure>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::open_stream_with_intent(
            stream,
            pid,
            session_id,
            peer,
            settings,
            ViewerInputIntent::Interactive,
        )
        .await
    }

    pub async fn open_stream_with_intent<S>(
        stream: S,
        pid: u32,
        session_id: u32,
        peer: String,
        settings: StreamSettings,
        input_intent: ViewerInputIntent,
    ) -> Result<Self, UserViewerOpenFailure>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::open_stream_checked(stream, pid, session_id, peer, settings, input_intent, None).await
    }

    async fn open_stream_checked<S>(
        mut stream: S,
        pid: u32,
        session_id: u32,
        peer: String,
        settings: StreamSettings,
        input_intent: ViewerInputIntent,
        expected_service: Option<(&str, u32)>,
    ) -> Result<Self, UserViewerOpenFailure>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let hello = ControlMessage::Hello {
            role: PipeRole::UserViewer,
            pid,
            session_id,
            protocol_version: IPC_VERSION,
        };
        write_control_with_timeout(&mut stream, &hello, WRITE_TIMEOUT)
            .await
            .map_err(|err| UserViewerOpenFailure {
                issue: Some(StreamIssue::Connection),
                message: err.to_string(),
                retryable: true,
            })?;

        let mut reader = FrameReader::new();
        let welcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_control(&mut stream))
            .await
            .map_err(|_| UserViewerOpenFailure {
                issue: Some(StreamIssue::Connection),
                message: "viewer pipe Welcome timed out".to_owned(),
                retryable: true,
            })?
            .map_err(|err| UserViewerOpenFailure {
                issue: Some(StreamIssue::Connection),
                message: err.to_string(),
                retryable: true,
            })?;
        match welcome {
            ControlMessage::Welcome {
                service_name,
                service_pid,
                protocol_version,
                ..
            } if protocol_version == IPC_VERSION => {
                if let Some((expected_name, expected_pid)) = expected_service
                    && (service_name != expected_name || service_pid != expected_pid)
                {
                    return Err(UserViewerOpenFailure {
                        issue: Some(StreamIssue::Denied),
                        message: format!(
                            "viewer pipe Welcome identity mismatch: got ({service_name}, pid={service_pid}), expected ({expected_name}, pid={expected_pid})"
                        ),
                        retryable: false,
                    });
                }
            }
            ControlMessage::Shutdown { reason } => {
                return Err(UserViewerOpenFailure {
                    issue: Some(StreamIssue::Denied),
                    message: reason.unwrap_or_else(|| "viewer pipe rejected".to_owned()),
                    retryable: false,
                });
            }
            other => {
                return Err(UserViewerOpenFailure {
                    issue: Some(StreamIssue::Connection),
                    message: format!("unexpected handshake message: {other:?}"),
                    retryable: false,
                });
            }
        }

        write_json_frame_with_timeout(
            &mut stream,
            &ViewerOpen {
                version: PROTOCOL_VERSION,
                capabilities: ViewerCapabilities::desktop(settings.codec),
                request: UserViewerClientMessage::Open {
                    peer,
                    settings,
                    input_intent,
                },
            },
            WRITE_TIMEOUT,
        )
        .await
        .map_err(|err| UserViewerOpenFailure {
            issue: Some(StreamIssue::Connection),
            message: err.to_string(),
            retryable: true,
        })?;

        let first = tokio::time::timeout(CONTROL_RPC_TIMEOUT, reader.read_raw_frame(&mut stream))
            .await
            .map_err(|_| UserViewerOpenFailure {
                issue: Some(StreamIssue::Connection),
                message: "remote desktop stream open timed out".to_owned(),
                retryable: true,
            })?
            .map_err(|err| UserViewerOpenFailure {
                issue: Some(StreamIssue::Connection),
                message: err.to_string(),
                retryable: true,
            })?;

        if first.0 != FrameKind::ControlJson {
            return Err(UserViewerOpenFailure {
                issue: Some(StreamIssue::InvalidMedia),
                message: "expected Opened control frame".to_owned(),
                retryable: false,
            });
        }
        let opened_msg: UserViewerServerMessage =
            serde_json::from_slice(&first.1).map_err(|err| UserViewerOpenFailure {
                issue: Some(StreamIssue::InvalidMedia),
                message: err.to_string(),
                retryable: false,
            })?;
        let info = match opened_msg {
            UserViewerServerMessage::Opened { info } => *info,
            UserViewerServerMessage::OpenFailed {
                issue,
                message,
                retryable,
            } => {
                return Err(UserViewerOpenFailure {
                    issue,
                    message,
                    retryable,
                });
            }
            other => {
                return Err(UserViewerOpenFailure {
                    issue: Some(StreamIssue::InvalidMedia),
                    message: format!("unexpected server response to Open: {other:?}"),
                    retryable: false,
                });
            }
        };

        let opened: ViewerOpened =
            serde_json::from_slice(&first.1).map_err(|err| UserViewerOpenFailure {
                issue: Some(StreamIssue::InvalidMedia),
                message: err.to_string(),
                retryable: false,
            })?;
        if opened.version != PROTOCOL_VERSION || info.media_epoch == 0 || info.session_id == 0 {
            return Err(UserViewerOpenFailure {
                issue: Some(StreamIssue::InvalidMedia),
                message: "invalid v3 viewer session".into(),
                retryable: false,
            });
        }
        let (mut read_half, mut write_half) = tokio::io::split(stream);
        let (in_tx, mut in_rx) = mpsc::channel::<QueuedCommand<ViewerCommandEnvelope>>(128);
        let (close_tx, close_rx) = oneshot::channel();
        let (keyframe_tx, mut keyframe_rx) = watch::channel(None::<u64>);
        // Opened binds this dedicated pipe to a logical stream. Binary
        // media frames only need to identify the track's current epoch.
        let scope = SessionScope {
            stream_id: info.session_id,
        };
        let epochs = EpochScope::from(&info);
        let video_inbox = ProxyMediaInbox::new(scope, epochs.media_epoch);
        let audio_inbox = Arc::new(ProxyAudioInbox::new(epochs.audio_epoch));
        let (route_tx, route_rx) = watch::channel(info.initial_route);
        let cancel = CancellationToken::new();
        let terminal_issue: Arc<Mutex<Option<(StreamIssue, String)>>> = Arc::new(Mutex::new(None));

        let writer_cancel = cancel.clone();
        tokio::spawn(async move {
            let mut write_failed = false;
            loop {
                let out = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    item = in_rx.recv() => match item {
                        Some(out) => out.take(),
                        None => break,
                    },
                    changed = keyframe_rx.changed() => {
                        if changed.is_err() { break; }
                        let epoch = *keyframe_rx.borrow_and_update();
                        if let Some(media_epoch) = epoch {
                            let request = ViewerCommandEnvelope {
                                video_paused: None,
                                geometry_generation: media_epoch,
                                request: UserViewerClientMessage::RequestKeyframe {
                                    media_epoch,
                                    reason: KeyframeReason::SequenceGap,
                                },
                            };
                            if write_json_frame_with_timeout(&mut write_half, &request, WRITE_TIMEOUT).await.is_err() {
                                write_failed = true;
                                break;
                            }
                        }
                        continue;
                    }
                };
                if write_json_frame_with_timeout(&mut write_half, &out, WRITE_TIMEOUT)
                    .await
                    .is_err()
                {
                    write_failed = true;
                    break;
                }
                if matches!(out.request, UserViewerClientMessage::Close) {
                    // This half is done; the reader still owns the wire receipt.
                    return;
                }
            }
            // If the write half failed (e.g. the service closed the pipe right
            // after flushing `Closed { issue, reason }`), keep `in_rx` alive for
            // a brief drain window so the reader can consume the terminal frame
            // and populate `terminal_issue` before input sees channel closure.
            drop(write_half);
            if write_failed && !writer_cancel.is_cancelled() {
                let _ = tokio::time::timeout(
                    VIEWER_CLOSE_DRAIN_TIMEOUT,
                    writer_cancel.cancelled(),
                )
                .await;
            }
            drop(in_rx);
            writer_cancel.cancel();
        });

        let reader_cancel = cancel.clone();
        let reader_video = Arc::clone(&video_inbox);
        let reader_audio = Arc::clone(&audio_inbox);
        let reader_terminal_issue = Arc::clone(&terminal_issue);
        let reader_kf_tx = keyframe_tx;
        tokio::spawn(async move {
            let mut media = MediaReceiver::new(MediaWire::ViewerProxy, scope, epochs);
            loop {
                let raw = tokio::select! {
                    biased;
                    _ = reader_cancel.cancelled() => break,
                    res = reader.read_raw_frame(&mut read_half) => match res {
                        Ok(frame) => frame,
                        Err(err) => {
                            reader_video.push_terminal_err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                err.to_string(),
                            ));
                            break;
                        }
                    },
                };
                match raw {
                    (FrameKind::ControlJson, payload) => {
                        let Ok(msg) = serde_json::from_slice::<UserViewerServerMessage>(&payload)
                        else {
                            continue;
                        };
                        match msg {
                            UserViewerServerMessage::EpochReset {
                                media_epoch,
                                reason,
                                rotation,
                                codec,
                                encoder_name,
                                width,
                                height,
                            } => {
                                if media.reset_video(media_epoch) {
                                    reader_video.push_control(ViewerMediaEvent::EpochReset {
                                        media_epoch,
                                        reason,
                                        rotation,
                                        codec,
                                        encoder_name,
                                        width,
                                        height,
                                    });
                                }
                            }
                            UserViewerServerMessage::SequenceGap {
                                media_epoch,
                                expected,
                                got,
                            } => reader_video.push_control(ViewerMediaEvent::SequenceGap {
                                media_epoch,
                                expected,
                                got,
                            }),
                            UserViewerServerMessage::DisplaysUpdated {
                                displays,
                                active_display_id,
                                mode_notice,
                            } => reader_video.push_control(ViewerMediaEvent::DisplaysUpdated {
                                displays,
                                active_display_id,
                                mode_notice,
                            }),
                            UserViewerServerMessage::CtrlAltDelResult { outcome, detail } => {
                                reader_video.push_control(ViewerMediaEvent::CtrlAltDelResult {
                                    outcome,
                                    detail,
                                })
                            }
                            UserViewerServerMessage::HostTelemetry { encode_us } => {
                                reader_video.push_control(ViewerMediaEvent::HostTelemetry {
                                    encode_us,
                                })
                            }
                            UserViewerServerMessage::AudioEpochReset {
                                audio_epoch,
                                reason,
                            } => {
                                if media.reset_audio(audio_epoch) {
                                    reader_audio.reset(
                                        audio_epoch,
                                        ViewerAudioEvent::EpochReset {
                                            audio_epoch,
                                            reason,
                                        },
                                    );
                                }
                            }
                            UserViewerServerMessage::AudioStateChanged { state, host_muted } => {
                                reader_audio.update_host_state(ViewerAudioEvent::StateChanged {
                                    state,
                                    host_muted,
                                });
                            }
                            UserViewerServerMessage::RouteUpdated { kind, rtt_ms } => {
                                let _ = route_tx.send(kind.map(|k| (k, rtt_ms)));
                            }
                            UserViewerServerMessage::Closed { issue, reason } => {
                                let _ = close_tx.send(reason.clone());
                                let msg = reason.unwrap_or_else(|| "stream closed".to_owned());
                                if let Some(issue) = issue
                                    && issue != StreamIssue::Interrupted
                                {
                                    *reader_terminal_issue
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) =
                                        Some((issue, msg.clone()));
                                    reader_video.push_terminal_err(
                                        crate::desktop_stream::issue_to_io(issue, msg),
                                    );
                                } else {
                                    reader_video.push_terminal_err(io::Error::new(
                                        io::ErrorKind::ConnectionReset,
                                        msg,
                                    ));
                                }
                                break;
                            }
                            UserViewerServerMessage::Opened { .. }
                            | UserViewerServerMessage::OpenFailed { .. } => {}
                        }
                    }
                    (FrameKind::BinaryPayload, payload) => {
                        let Some((&tag, body)) = payload.split_first() else {
                            continue;
                        };
                        let Ok(channel) = BinaryChannelKind::try_from(tag) else {
                            continue;
                        };
                        match channel {
                            BinaryChannelKind::VideoFrame => {
                                if let Ok(Some(packet)) = media.video(body) {
                                    let epoch = packet.media.scope.epoch;
                                    if reader_video.push_video(packet) {
                                        reader_kf_tx.send_replace(Some(epoch));
                                    }
                                }
                            }
                            BinaryChannelKind::AudioFrame => {
                                if let Ok(Some(packet)) = media.audio(body) {
                                    reader_audio.push(packet);
                                }
                            }
                            BinaryChannelKind::CursorUpdate => {
                                if let Ok(decoded) = decode_cursor_update(body) {
                                    reader_video.push_cursor(decoded.update);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            reader_video.close();
            reader_audio.close();
            reader_cancel.cancel();
        });

        let video = ProxyViewerVideo {
            inbox: video_inbox,
            current_epoch: Arc::new(AtomicU64::new(info.media_epoch)),
            terminal_issue: Arc::clone(&terminal_issue),
        };
        let audio = ProxyAudioReceiver {
            inbox: audio_inbox,
            active_epoch: Arc::new(AtomicU64::new(info.audio_epoch)),
            host_state: Arc::new(Mutex::new(info.audio_state)),
            host_muted: Arc::new(AtomicBool::new(info.host_muted)),
        };
        let input = ProxyViewerInput {
            capabilities: opened.inputs,
            current_epoch: video.current_epoch.clone(),
            tx: in_tx,
            tail: PointerTail(None),
            submitted: None,
            close_receipt: Some(close_rx),
            cancel,
            terminal_issue,
        };

        Ok(Self {
            info,
            video,
            input,
            audio,
            route_rx,
        })
    }

    /// Opens a dedicated Conn #2 viewer session over the Windows User Pipe
    /// after authenticating the pipe server's OS PID against SCM.
    #[cfg(windows)]
    pub async fn open_named_pipe(
        pipe_name: &str,
        service_name: &str,
        peer: String,
        settings: StreamSettings,
    ) -> Result<Self, UserViewerOpenFailure> {
        Self::open_named_pipe_with_intent(
            pipe_name,
            service_name,
            peer,
            settings,
            ViewerInputIntent::Interactive,
        )
        .await
    }

    #[cfg(windows)]
    pub async fn open_named_pipe_with_intent(
        pipe_name: &str,
        service_name: &str,
        peer: String,
        settings: StreamSettings,
        input_intent: ViewerInputIntent,
    ) -> Result<Self, UserViewerOpenFailure> {
        use super::ipc::{ServicePipeConnectError, connect_verified_service_pipe};

        let (pipe, expected_pid) =
            connect_verified_service_pipe(service_name, pipe_name, Duration::from_secs(3))
                .await
                .map_err(|error| UserViewerOpenFailure {
                    issue: Some(StreamIssue::Connection),
                    message: match error {
                        ServicePipeConnectError::NotRunning(status) => format!(
                            "service {service_name} is not active in SCM ({status:?}); refusing unauthenticated viewer pipe"
                        ),
                        ServicePipeConnectError::Pipe(err) => err.to_string(),
                        ServicePipeConnectError::Changed { expected_pid, status } => format!(
                            "service {service_name} state changed during viewer pipe connect (expected Running pid={expected_pid}, now {status:?})"
                        ),
                    },
                    retryable: true,
                })?;
        let pid = std::process::id();
        let session_id = current_windows_session_id().unwrap_or(0);
        Self::open_stream_checked(
            pipe,
            pid,
            session_id,
            peer,
            settings,
            input_intent,
            Some((service_name, expected_pid)),
        )
        .await
    }

    pub fn info(&self) -> &UserViewerOpenInfo {
        &self.info
    }

    pub fn into_parts(
        self,
    ) -> (
        ProxyViewerVideo,
        ProxyViewerInput,
        ProxyAudioReceiver,
        watch::Receiver<Option<(MemberPathKind, Option<u64>)>>,
    ) {
        (self.video, self.input, self.audio, self.route_rx)
    }
}

#[cfg(windows)]
pub(crate) fn current_windows_session_id() -> Option<u32> {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session_id = 0u32;
    let ok = unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) }.is_ok();
    ok.then_some(session_id)
}

#[cfg(test)]
mod node_directory_tests {
    use super::*;
    use crate::{
        desktop_stream::CtrlAltDelOutcome,
        local_api::tests::{DAMAGED_FLAT_STATE, assert_damaged_state_unchanged, join_invitation},
        native_network::NativeNetwork,
        windows_service::agent_bridge::ServiceSasDispatcher,
    };
    use std::fs;

    fn node_host(data_dir: &Path) -> Arc<ServiceNodeHost> {
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        ServiceNodeHost::new(
            data_dir.to_owned(),
            agent,
            LeaseRegistry::new(),
            CancellationToken::new(),
        )
    }

    fn check(data_dir: &Path, expected: Result<NodeDirectory, io::ErrorKind>) {
        let reopen = resolve_node_directory(data_dir).map_err(|error| error.kind());
        assert_eq!(reopen, expected);
        let host = node_host(data_dir);
        let onboarding =
            match host.begin_onboarding_op(&CancellationToken::new(), OnboardingKind::Initialize) {
                Ok((_guard, _, node_dir, _)) => Ok(NodeDirectory::Fresh { node_dir }),
                Err(InitializationFailure::Existing(node_dir)) => {
                    Ok(NodeDirectory::Existing { node_dir })
                }
                Err(InitializationFailure::Inspect(error)) => Err(error.kind()),
                Err(other) => panic!("unexpected onboarding failure: {other:?}"),
            };
        assert_eq!(onboarding, reopen);
    }

    #[tokio::test]
    async fn host_init_and_join_reopen_the_same_nested_identity() {
        for initialize in [
            ServiceInitialization::Create(None, None),
            ServiceInitialization::Join(join_invitation().await, None),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let data = tmp.path().canonicalize().unwrap().join("data");
            fs::create_dir(&data).unwrap();
            let host = node_host(&data);
            let _admission = host
                .initialize_client(&CancellationToken::new(), initialize, false)
                .await
                .unwrap();
            let id = host.active_client().unwrap().status().await.node.node_id;
            host.shutdown().await;
            let nested = data.join("node");
            assert!(nested.join("node.key").is_file());
            assert!(!data.join("node.key").exists());
            check(
                &data,
                Ok(NodeDirectory::Existing {
                    node_dir: nested.clone(),
                }),
            );

            #[cfg(windows)]
            {
                let reopened = node_host(&data);
                assert!(reopened.try_open_unattended().await.unwrap());
                let status = reopened.active_client().unwrap().status().await;
                assert_eq!(status.node.node_id, id);
                reopened.shutdown().await;
            }
            #[cfg(not(windows))]
            {
                let reopened = NativeNetwork::open(&nested).await.unwrap();
                assert_eq!(reopened.status().node_id, id);
                reopened.close().await;
            }
        }
    }

    #[tokio::test]
    async fn onboarding_prefers_a_nested_identity_to_a_flat_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().canonicalize().unwrap().join("data");
        NativeNetwork::create(&data).await.unwrap().close().await;
        check(
            &data,
            Ok(NodeDirectory::Existing {
                node_dir: data.clone(),
            }),
        );
        let nested = data.join("node");
        NativeNetwork::create(&nested).await.unwrap().close().await;
        check(&data, Ok(NodeDirectory::Existing { node_dir: nested }));
    }

    #[tokio::test]
    async fn onboarding_never_bypasses_partial_state() {
        let invitation = join_invitation().await;
        for marker in DAMAGED_FLAT_STATE.iter().copied().chain([
            "management.sqlite",
            "identity.key",
            "management.db",
            "anchor",
            "migration.invitation",
            "migration.managed",
            "migration.restart",
            "migration.switched",
            "replacement.source",
            "replacement.retired",
        ]) {
            let tmp = tempfile::tempdir().unwrap();
            let data = tmp.path().canonicalize().unwrap().join("data");
            fs::create_dir(&data).unwrap();
            let nested = data.join("node");
            let path = data.join(marker);
            fs::write(&path, b"corrupt").unwrap();
            let host = node_host(&data);
            for initialize in [
                ServiceInitialization::Create(None, None),
                ServiceInitialization::Join(invitation.clone(), None),
            ] {
                assert!(
                    matches!(
                        host.initialize_client(&CancellationToken::new(), initialize, false).await,
                        Err(InitializationFailure::Existing(dir)) if dir == data
                    ),
                    "{marker}"
                );
            }
            #[cfg(windows)]
            assert!(
                matches!(
                    host.try_open_unattended().await,
                    Err(crate::windows_service::agent_bridge::UnattendedOpenError::OpenFailed { node_dir, .. }) if node_dir == data
                ),
                "{marker}"
            );
            assert!(host.active_client().is_none());
            host.shutdown().await;
            assert_damaged_state_unchanged(&data, marker);
            fs::create_dir(&nested).unwrap();
            check(
                &data,
                Ok(NodeDirectory::Existing {
                    node_dir: data.clone(),
                }),
            );
            fs::rename(&path, nested.join(marker)).unwrap();
            check(
                &data,
                Ok(NodeDirectory::Existing {
                    node_dir: nested.clone(),
                }),
            );
        }
    }

    #[test]
    fn only_a_readable_layout_without_markers_is_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().canonicalize().unwrap().join("data");
        let nested = data.join("node");
        check(
            &data,
            Ok(NodeDirectory::Fresh {
                node_dir: nested.clone(),
            }),
        );
        // HostLease leaves its real sibling lock behind.
        assert!(data.join("node.host-lock").is_file());
        check(
            &data,
            Ok(NodeDirectory::Fresh {
                node_dir: nested.clone(),
            }),
        );
        fs::remove_file(data.join("node.host-lock")).unwrap();
        check(
            &data,
            Ok(NodeDirectory::Fresh {
                node_dir: nested.clone(),
            }),
        );

        fs::write(data.join("network.anchor"), b"partial").unwrap();
        fs::write(&nested, b"not a directory").unwrap();
        check(&data, Err(io::ErrorKind::NotADirectory));
        check(&nested, Err(io::ErrorKind::NotADirectory));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_node_directory_is_not_fresh() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("node");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("network.anchor"), b"partial").unwrap();
        let permissions = fs::metadata(&nested).unwrap().permissions();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0)).unwrap();
        // Privileged test processes can still read a mode-000 directory.
        if fs::read_dir(&nested).is_err() {
            check(tmp.path(), Err(io::ErrorKind::PermissionDenied));
        }
        fs::set_permissions(nested, permissions).unwrap();
    }
}

#[cfg(test)]
mod viewer_lifetime_and_audio_tests {
    use super::*;
    use crate::{
        desktop_stream::{Codec, CtrlAltDelOutcome, DisplayTopology},
        windows_service::agent_bridge::ServiceSasDispatcher,
    };

    #[tokio::test]
    async fn service_log_export_drops_partial_lines_and_redacts_secrets() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.log");
        let safe = "link online\n";
        let tail = format!(
            "partial-secret-value\n{safe}password=hunter2\nAuthorization: Bearer abc\n\
             relay=https://user:pass@example.com/\nrecovery_card=paper\n"
        );
        std::fs::write(&path, format!("token={tail}")).unwrap();
        let text = read_redacted_service_log(Some(&path), Some(tail.len()))
            .await
            .unwrap();
        assert_eq!(text, format!("{safe}{}", "[redacted]\n".repeat(4)));
        assert!(read_redacted_service_log(None, None).await.is_err());
        assert!(
            read_redacted_service_log(Some(&path.with_extension("missing")), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn clear_partial_requires_companion_file_io() {
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let host = ServiceNodeHost::new(
            PathBuf::new(),
            agent,
            LeaseRegistry::new(),
            CancellationToken::new(),
        );
        let (events, _receiver) = mpsc::channel(1);
        let result = host
            .handle_request(
                UserControlRequest::ClearFilePartial {
                    task: "test-task".to_owned(),
                },
                ServiceRuntimeSnapshot::default(),
                events,
                CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(result, UserControlResponse::CodedError { code, .. } if code == ERR_NO_INTERACTIVE_COMPANION)
        );
    }

    fn client(cancel: CancellationToken) -> UserViewerClient {
        let (tx, _) = mpsc::channel(1);
        let (_, route_rx) = watch::channel(None);
        UserViewerClient {
            info: UserViewerOpenInfo {
                rotation: Default::default(),
                session_id: 1,
                media_epoch: 1,
                audio_epoch: 1,
                audio_state: AudioHostState::Unavailable,
                host_muted: false,
                codec: Codec::H264,
                supported_codecs: Vec::new(),
                encoder_name: None,
                frame_size: (1, 1),
                displays: DisplayTopology {
                    displays: Vec::new(),
                    active_display_id: None,
                    mode_notice: None,
                },
                initial_route: None,
            },
            video: ProxyViewerVideo {
                inbox: ProxyMediaInbox::new(SessionScope { stream_id: 1 }, 1),
                current_epoch: Arc::new(AtomicU64::new(1)),
                terminal_issue: Arc::new(Mutex::new(None)),
            },
            input: ProxyViewerInput {
                capabilities: InputCapabilities::WINDOWS,
                current_epoch: Arc::new(AtomicU64::new(1)),
                tx,
                tail: PointerTail(None),
                submitted: None,
                close_receipt: None,
                cancel,
                terminal_issue: Arc::new(Mutex::new(None)),
            },
            audio: ProxyAudioReceiver {
                inbox: Arc::new(ProxyAudioInbox::new(1)),
                active_epoch: Arc::new(AtomicU64::new(1)),
                host_state: Arc::new(Mutex::new(AudioHostState::Unavailable)),
                host_muted: Arc::new(AtomicBool::new(false)),
            },
            route_rx,
        }
    }

    #[test]
    fn dropping_the_viewer_or_its_input_part_closes_transport() {
        let cancel = CancellationToken::new();
        drop(client(cancel.clone()));
        assert!(cancel.is_cancelled());

        let cancel = CancellationToken::new();
        let (_video, input, _audio, _route) = client(cancel.clone()).into_parts();
        assert!(!cancel.is_cancelled());
        drop(input);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn hide_purges_fragments_and_restore_waits_for_one_idr() {
        let keyframe = Arc::new(Notify::new());
        let proxy = ViewerProxyEgress::new(
            SessionScope { stream_id: 7 },
            EpochScope {
                media_epoch: 1,
                audio_epoch: 1,
            },
            keyframe.clone(),
        );
        let send = |sequence, random_access| {
            proxy.push_video(
                1,
                Frame {
                    sequence,
                    capture_us: 1,
                    random_access,
                    data: vec![5; 70_000],
                },
            )
        };
        send(1, true);
        assert!(proxy.pop_next().is_some());
        assert!(!proxy.set_video_paused(true));
        send(2, true);
        assert!(proxy.pop_next().is_none());
        assert!(proxy.set_video_paused(false));
        assert!(!proxy.set_video_paused(false));
        send(3, false);
        assert!(proxy.pop_next().is_none());
        send(4, true);
        assert!(proxy.pop_next().is_some());
        use futures_util::FutureExt;
        assert!(keyframe.notified().now_or_never().is_none());
    }

    #[test]
    fn pointer_tail_stops_at_buttons_consumption_and_generation_changes() {
        let mut tail = PointerTail(None);
        let before = tail.queue(Some(1), 0).unwrap();
        for pos in 1..=1000 {
            assert!(tail.queue(Some(1), pos).is_none());
        }
        let edge = tail.queue(None, -1).unwrap();
        let after = tail.queue(Some(1), 1001).unwrap();
        let next = tail.queue(Some(2), 1002).unwrap();
        assert_eq!(
            [before.take(), edge.take(), after.take(), next.take()],
            [1000, -1, 1001, 1002]
        );
        assert_eq!(tail.queue(Some(2), 1003).unwrap().take(), 1003);
    }

    #[tokio::test]
    async fn proxy_admission_is_not_a_grant_and_release_retires_submission() {
        use crate::desktop_stream::{InputReadiness, PresentationRetry};
        let mut viewer = client(CancellationToken::new());
        let input = &mut viewer.input;
        let (tx, rx) = mpsc::channel(8);
        input.tx = tx;
        let mut retry = PresentationRetry::default();
        let now = std::time::Instant::now();
        let due = now + Duration::from_secs(1);
        let present = retry.presented(1, 10, now);
        input.send(present.clone()).await.unwrap();
        assert_eq!(input.readiness(), InputReadiness::Submitted);
        assert!(retry.retry(1, input.readiness(), now).is_none());
        input
            .send(retry.retry(1, input.readiness(), due).unwrap())
            .await
            .unwrap();
        assert!(retry.retry(1, input.readiness(), due).is_none());
        input.send(ViewerEvent::ReleaseInput).await.unwrap();
        assert_eq!(input.readiness(), InputReadiness::Released);
        input.send(present.clone()).await.unwrap();
        input.current_epoch.store(2, Ordering::Release);
        input.send(present).await.unwrap();
        assert_eq!(input.readiness(), InputReadiness::Released);
        assert_eq!(rx.len(), 4);
    }

    #[tokio::test]
    async fn stale_proxy_audio_is_skipped_before_decode_with_one_discontinuity() {
        let inbox = ProxyAudioInbox::new(1);
        let packet = |seq| ScopedFrame {
            scope: TrackScope {
                session: SessionScope { stream_id: 7 },
                epoch: 1,
            },
            frame: AudioFrame::opus(seq, 100, vec![1]),
        };
        inbox.push(packet(1));
        inbox.state.lock().unwrap().frames[0].0 -= Duration::from_secs(1);
        inbox.push(packet(2));
        inbox.push(packet(3));
        for seq in [2, 3] {
            let Some(AudioIn::Frame(frame)) = inbox.next().await else {
                panic!("missing audio")
            };
            let mut expected = packet(seq).frame;
            if seq == 2 {
                expected.flags |= crate::desktop_stream_wire::AUDIO_FLAG_DISCONTINUITY;
            }
            assert_eq!(frame.frame, expected);
        }
    }

    #[tokio::test]
    async fn oversized_reply_and_full_conflict_page_leave_control_pipe_usable() {
        use miocube_types::virtual_network::{
            SUBNET_CONFLICT_PAGE_BYTES, SubnetAcceptMode, SubnetConflictQuery,
            SubnetRouteBlockReason,
        };
        let query = SubnetConflictQuery {
            revision: miocube_types::DigestId::from_bytes([7; 32]),
            route_id: "main".into(),
            mode: SubnetAcceptMode::BareIpv4,
            reason: SubnetRouteBlockReason::RemoteOverlap,
            offset: 0,
        };
        assert_eq!(
            super::super::user_protocol::required_control_tier(
                &UserControlRequest::SubnetConflicts {
                    query: query.clone()
                }
            ),
            miocube_types::host_ipc::LocalApiAccessTier::ReadOnly
        );
        let ids: Vec<_> = (0..2000).map(|id| format!("{id:064}")).collect();
        let page = query
            .page(query.revision, ids.iter().map(String::as_str))
            .unwrap();
        assert_eq!(page.next_offset, Some(page.conflicts.len()));
        assert!(serde_json::to_vec(&page).unwrap().len() <= SUBNET_CONFLICT_PAGE_BYTES);

        let (_, mut urgent) = mpsc::channel(1);
        let mut bytes = Vec::new();
        for (request_id, result) in [
            (
                1,
                UserControlResponse::Message {
                    message: "x".repeat(MAX_FRAME_BYTES),
                },
            ),
            (
                2,
                UserControlResponse::SubnetConflicts { page: page.clone() },
            ),
            (3, UserControlResponse::Pong { seq: 42 }),
        ] {
            write_control_reply(
                &mut bytes,
                UserControlServerMessage::Response { request_id, result },
                &mut urgent,
            )
            .await
            .unwrap();
        }
        let mut source = bytes.as_slice();
        let mut reader = FrameReader::new();
        for id in 1..=3 {
            let (kind, body) = reader.read_raw_frame(&mut source).await.unwrap();
            assert_eq!(kind, FrameKind::ControlJson);
            let UserControlServerMessage::Response { request_id, result } =
                serde_json::from_slice(&body).unwrap()
            else {
                panic!("expected response")
            };
            assert_eq!(request_id, id);
            match (id, result) {
                (1, UserControlResponse::Error { .. })
                | (3, UserControlResponse::Pong { seq: 42 }) => {}
                (2, UserControlResponse::SubnetConflicts { page: received }) => {
                    assert_eq!(received, page)
                }
                _ => panic!("unexpected response"),
            }
        }
        assert!(source.is_empty());
    }

    #[tokio::test]
    async fn audio_epoch_reset_discards_old_frames_in_both_queues() {
        let session = SessionScope { stream_id: 7 };
        let epochs = EpochScope {
            media_epoch: 1,
            audio_epoch: 1,
        };
        let frame = AudioFrame::opus(1, 100, vec![1]);
        let egress = ViewerProxyEgress::new(session, epochs, Arc::new(Notify::new()));
        egress.push_audio(1, frame.clone());
        assert!(
            egress.push_control(UserViewerServerMessage::AudioEpochReset {
                audio_epoch: 2,
                reason: None,
            })
        );
        egress.push_audio(1, frame.clone()); // Late old audio must not re-enter.
        egress.push_audio(2, frame);
        assert!(matches!(
            egress.pop_next(),
            Some(NextViewerOut::Control(
                UserViewerServerMessage::AudioEpochReset { audio_epoch: 2, .. }
            ))
        ));

        let mut reader = MediaReceiver::new(MediaWire::ViewerProxy, session, epochs);
        let inbox = ProxyAudioInbox::new(1);
        assert!(reader.reset_audio(2));
        inbox.reset(
            2,
            ViewerAudioEvent::EpochReset {
                audio_epoch: 2,
                reason: None,
            },
        );
        let Some(NextViewerOut::Frame(IpcFrame::Binary(frame))) = egress.pop_next() else {
            panic!("expected new-epoch audio after the barrier");
        };
        inbox.push(reader.audio(&frame.payload).unwrap().unwrap());
        assert!(egress.pop_next().is_none());

        assert!(matches!(
            inbox.next().await,
            Some(AudioIn::Control(ViewerAudioEvent::EpochReset {
                audio_epoch: 2,
                ..
            }))
        ));
        let Some(AudioIn::Frame(frame)) = inbox.next().await else {
            panic!("expected new-epoch audio from the inbox");
        };
        assert_eq!(frame.scope.epoch, 2);
    }

    #[test]
    fn viewer_egress_reserves_both_track_barriers_and_the_close_receipt() {
        let egress = ViewerProxyEgress::new(
            SessionScope { stream_id: 1 },
            EpochScope {
                media_epoch: 1,
                audio_epoch: 1,
            },
            Arc::new(Notify::new()),
        );
        for _ in 0..USER_VIEWER_CONTROL_CAPACITY {
            assert!(
                egress.push_control(UserViewerServerMessage::CtrlAltDelResult {
                    outcome: CtrlAltDelOutcome::Sent,
                    detail: None,
                })
            );
        }
        for media_epoch in [2, 3, 2] {
            assert!(egress.push_control(UserViewerServerMessage::EpochReset {
                media_epoch,
                reason: None,
                rotation: Default::default(),
                codec: Codec::H264,
                encoder_name: None,
                width: 1920,
                height: 1080,
            }));
        }
        assert!(
            egress.push_control(UserViewerServerMessage::AudioEpochReset {
                audio_epoch: 2,
                reason: None,
            })
        );
        assert!(
            egress.push_control(UserViewerServerMessage::AudioStateChanged {
                state: AudioHostState::Unavailable,
                host_muted: false,
            })
        );
        assert!(matches!(
            egress.pop_next(),
            Some(NextViewerOut::Control(
                UserViewerServerMessage::EpochReset { media_epoch: 3, .. }
            ))
        ));
        assert!(matches!(
            egress.pop_next(),
            Some(NextViewerOut::Control(
                UserViewerServerMessage::AudioEpochReset { audio_epoch: 2, .. }
            ))
        ));
        assert!(matches!(
            egress.pop_next(),
            Some(NextViewerOut::Control(
                UserViewerServerMessage::AudioStateChanged {
                    state: AudioHostState::Unavailable,
                    ..
                }
            ))
        ));
        egress.close(ViewerCloseNotice::default());
        assert!(matches!(
            egress.pop_next(),
            Some(NextViewerOut::Control(UserViewerServerMessage::Closed {
                issue: None,
                reason: None,
            }))
        ));
        assert!(matches!(egress.pop_next(), Some(NextViewerOut::Closed)));
    }

    #[tokio::test]
    async fn service_clipboard_enable_rejected_in_session_zero_while_disable_is_permitted() {
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let host = ServiceNodeHost::new(
            PathBuf::new(),
            agent,
            LeaseRegistry::new(),
            CancellationToken::new(),
        );
        let (events, _receiver) = mpsc::channel(1);
        let enable_result = host
            .handle_request(
                UserControlRequest::SetClipboardEnabled { enabled: true },
                ServiceRuntimeSnapshot::default(),
                events.clone(),
                CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(enable_result, UserControlResponse::Error { ref message } if message == SERVICE_CLIPBOARD_UNAVAILABLE),
            "expected SERVICE_CLIPBOARD_UNAVAILABLE, got {enable_result:?}"
        );

        // Disabling clipboard must NOT return SERVICE_CLIPBOARD_UNAVAILABLE; without an
        // opened node it follows the standard "节点尚未打开" path.
        let disable_result = host
            .handle_request(
                UserControlRequest::SetClipboardEnabled { enabled: false },
                ServiceRuntimeSnapshot::default(),
                events,
                CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(disable_result, UserControlResponse::Error { ref message } if message == "节点尚未打开"),
            "expected 节点尚未打开 on disable without client, got {disable_result:?}"
        );
    }

    #[tokio::test]
    async fn clipboard_negotiation_without_a_backend_does_not_enable_clipboard() {
        let shutdown = CancellationToken::new();
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let host = ServiceNodeHost::new(
            PathBuf::new(),
            agent,
            LeaseRegistry::new(),
            shutdown.clone(),
        );
        let (server, mut companion) = tokio::io::duplex(8192);
        let task = tokio::spawn({
            let hub = host.collab_hub.clone();
            let cancel = shutdown.clone();
            async move {
                hub.serve_connection(
                    server,
                    FrameReader::new(),
                    ValidatedPipeClient {
                        pid: 123,
                        session_id: 1,
                    },
                    1,
                    cancel.clone(),
                    cancel.clone(),
                    cancel,
                )
                .await
            }
        });
        write_control_with_timeout(
            &mut companion,
            &ControlMessage::CollabAttach {
                capabilities: vec![
                    CAP_CLIPBOARD_V1.into(),
                    super::super::collab_proto::CAP_FILE_DRAG_V1.into(),
                ],
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        assert!(matches!(
            FrameReader::new().read_control(&mut companion).await.unwrap(),
            ControlMessage::CollabAttached { capabilities, .. }
                if capabilities.iter().any(|cap| cap == CAP_CLIPBOARD_V1)
        ));
        let capability = host.clipboard_capability_probe()();
        assert!(!capability.read && !capability.write);
        assert_eq!(
            host.set_clipboard_enabled(true)
                .await
                .unwrap_err()
                .to_string(),
            SERVICE_CLIPBOARD_UNAVAILABLE
        );
        shutdown.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn interrupted_onboarding_waiter_does_not_drop_the_store_job() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let host = ServiceNodeHost::new(
            PathBuf::new(),
            agent,
            LeaseRegistry::new(),
            CancellationToken::new(),
        );
        let (opened, is_open) = oneshot::channel();
        let (settled, is_settled) = oneshot::channel();
        let waiter = tokio::spawn({
            let staging = staging.clone();
            async move {
                host.run_onboarding_worker(&CancellationToken::new(), move |_, caller| async move {
                    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
                    let pool = SqlitePoolOptions::new()
                        .connect_with(
                            SqliteConnectOptions::new()
                                .filename(staging.join("node.sqlite"))
                                .create_if_missing(true),
                        )
                        .await
                        .unwrap();
                    opened.send(()).unwrap();
                    caller.cancelled().await;
                    crate::sqlite_shutdown::close(&pool).await;
                    settled.send(std::fs::remove_dir_all(staging)).unwrap();
                })
                .await
            }
        });
        is_open.await.unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), is_settled)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!staging.exists());
    }

    struct DummyViewerOpener;

    impl UserViewerSessionOpener for DummyViewerOpener {
        fn open<'a>(
            &'a self,
            _peer: VerifyingKey,
            _settings: StreamSettings,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Err(UserViewerOpenFailure {
                    issue: None,
                    message: "dummy".to_owned(),
                    retryable: false,
                })
            })
        }
    }

    struct SlowRpcControlBackend {
        started: Arc<Notify>,
    }

    impl UserControlBackend for SlowRpcControlBackend {
        fn force_release_desktop_input(&self) {}

        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            _runtime: ServiceRuntimeSnapshot,
            _event_tx: mpsc::Sender<UserControlServerMessage>,
            _conn_cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                match request {
                    UserControlRequest::Ping { seq } => {
                        started.notify_waiters();
                        // Intentionally sleep longer than quick-reconnect window to verify
                        // Conn #1 releases its UserCompanion lease before RPC drain finishes.
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        UserControlResponse::Pong { seq }
                    }
                    _ => UserControlResponse::Ok,
                }
            })
        }
    }

    #[tokio::test]
    async fn conn2_viewer_quota_rejection_sends_shutdown_without_welcome() {
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let leases = LeaseRegistry::new();
        let backend = ServiceNodeHost::new(
            PathBuf::new(),
            Arc::clone(&agent),
            leases.clone(),
            CancellationToken::new(),
        );
        let hub = UserBridgeHub::new(
            ServiceConfig::default(),
            agent,
            leases.clone(),
            ServiceLinkLog::Inactive,
            backend as Arc<dyn UserControlBackend>,
            Arc::new(DummyViewerOpener),
        );
        let shutdown = CancellationToken::new();
        let session_cancel = CancellationToken::new();

        // Connect Conn #1 first.
        let (ctrl_client_io, ctrl_server_io) = tokio::io::duplex(16 * 1024);
        let ctrl_task = tokio::spawn({
            let hub = Arc::clone(&hub);
            let shutdown = shutdown.clone();
            let session_cancel = session_cancel.clone();
            async move {
                hub.serve_connection(
                    ctrl_server_io,
                    ValidatedPipeClient {
                        pid: 8100,
                        session_id: 1,
                    },
                    shutdown,
                    session_cancel,
                    || Some(1),
                )
                .await
            }
        });
        let ctrl = UserControlClient::connect_stream(ctrl_client_io, 8100, 1)
            .await
            .expect("connect Conn #1");

        // Exhaust all viewer_permits before a Conn #2 attempts handshake.
        let held_permits: Vec<_> = (0..MAX_VIEWER_CONNECTIONS)
            .map(|_| {
                Arc::clone(&hub.viewer_permits)
                    .try_acquire_owned()
                    .expect("acquire permit")
            })
            .collect();

        let (mut viewer_client_io, viewer_server_io) = tokio::io::duplex(16 * 1024);
        let viewer_task = tokio::spawn({
            let hub = Arc::clone(&hub);
            let shutdown = shutdown.clone();
            let session_cancel = session_cancel.clone();
            async move {
                hub.serve_connection(
                    viewer_server_io,
                    ValidatedPipeClient {
                        pid: 8100,
                        session_id: 1,
                    },
                    shutdown,
                    session_cancel,
                    || Some(1),
                )
                .await
            }
        });
        write_control_with_timeout(
            &mut viewer_client_io,
            &ControlMessage::Hello {
                role: PipeRole::UserViewer,
                pid: 8100,
                session_id: 1,
                protocol_version: IPC_VERSION,
            },
            WRITE_TIMEOUT,
        )
        .await
        .expect("send viewer Hello");

        // First server response MUST be Shutdown (never Welcome followed by Shutdown).
        let reply = FrameReader::new()
            .read_control(&mut viewer_client_io)
            .await
            .expect("read handshake rejection");
        assert!(
            matches!(
                reply,
                ControlMessage::Shutdown { reason: Some(ref r) }
                    if r.contains("too many concurrent viewer proxy sessions")
            ),
            "expected direct Shutdown rejection without Welcome, got {reply:?}"
        );
        assert!(matches!(
            viewer_task.await.unwrap(),
            Err(IpcError::UnauthorizedClient(_))
        ));

        drop(held_permits);
        ctrl.disconnect();
        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), ctrl_task).await;
    }

    #[tokio::test]
    async fn conn1_disconnect_releases_companion_lease_before_draining_slow_rpc() {
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let leases = LeaseRegistry::new();
        let rpc_started = Arc::new(Notify::new());
        let backend = Arc::new(SlowRpcControlBackend {
            started: Arc::clone(&rpc_started),
        });
        let hub = UserBridgeHub::new(
            ServiceConfig::default(),
            agent,
            leases.clone(),
            ServiceLinkLog::Inactive,
            backend as Arc<dyn UserControlBackend>,
            Arc::new(DummyViewerOpener),
        );
        let shutdown = CancellationToken::new();
        let session_cancel = CancellationToken::new();

        // Connect first Conn #1 (PID 9101, session 1) and start a slow 1.5s RPC.
        let (io1_client, io1_server) = tokio::io::duplex(16 * 1024);
        let task1 = tokio::spawn({
            let hub = Arc::clone(&hub);
            let shutdown = shutdown.clone();
            let session_cancel = session_cancel.clone();
            async move {
                hub.serve_connection(
                    io1_server,
                    ValidatedPipeClient {
                        pid: 9101,
                        session_id: 1,
                    },
                    shutdown,
                    session_cancel,
                    || Some(1),
                )
                .await
            }
        });
        let ctrl1 = UserControlClient::connect_stream(io1_client, 9101, 1)
            .await
            .expect("connect first Conn #1");
        assert_eq!(leases.active_user_companion(), Some((9101, 1)));

        let notified = rpc_started.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let slow_call = tokio::spawn({
            let ctrl1 = ctrl1.clone();
            async move {
                let _ = ctrl1.call(UserControlRequest::Ping { seq: 1 }).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(2), notified)
            .await
            .expect("slow RPC started");

        // Disconnect Conn #1 while the 1.5s RPC task is still draining.
        ctrl1.disconnect();
        slow_call.abort();

        // Replacement Conn #1 (PID 9102, same session 1) must succeed well before the
        // 1.5s RPC drain finishes and must immediately update active_user_companion().
        let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
        while leases.active_user_companion().is_some() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            leases.active_user_companion(),
            None,
            "old UserCompanion lease must be released before slow RPC drain finishes"
        );

        let (io2_client, io2_server) = tokio::io::duplex(16 * 1024);
        let task2 = tokio::spawn({
            let hub = Arc::clone(&hub);
            let shutdown = shutdown.clone();
            let session_cancel = session_cancel.clone();
            async move {
                hub.serve_connection(
                    io2_server,
                    ValidatedPipeClient {
                        pid: 9102,
                        session_id: 1,
                    },
                    shutdown,
                    session_cancel,
                    || Some(1),
                )
                .await
            }
        });
        let ctrl2 = tokio::time::timeout(
            Duration::from_millis(500),
            UserControlClient::connect_stream(io2_client, 9102, 1),
        )
        .await
        .expect("reconnect timed out")
        .expect("reconnect must not fail with CompanionAlreadyRegistered");
        assert_eq!(leases.active_user_companion(), Some((9102, 1)));

        ctrl2.disconnect();
        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), task1).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), task2).await;
    }

    #[tokio::test]
    async fn service_node_host_shutdown_cancels_inflight_onboarding_without_blocking() {
        let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let host = ServiceNodeHost::new(
            PathBuf::new(),
            agent,
            LeaseRegistry::new(),
            CancellationToken::new(),
        );
        host.set_startup_error(Some("transient open failure".to_owned()));

        // Simulate an in-flight onboarding operation owning `onboarding_busy` + `onboarding_cancel`
        // without holding `self.state` across `.await`.
        let op_cancel = host.shutdown.child_token();
        {
            let mut state = host.state.lock().unwrap();
            state.onboarding_busy = true;
            state.onboarding_cancel = Some(op_cancel.clone());
        }
        let op_task = tokio::spawn({
            let host = Arc::clone(&host);
            let cancel = op_cancel.clone();
            async move {
                let _guard = OnboardingOpGuard::new(&host, None);
                cancel.cancelled().await;
            }
        });

        // Snapshot read MUST NOT block while onboarding is in flight, and surfaces startup error.
        let snap = tokio::time::timeout(
            Duration::from_millis(200),
            host.build_ui_snapshot(ServiceRuntimeSnapshot::default()),
        )
        .await
        .expect("build_ui_snapshot must not block on in-flight onboarding")
        .unwrap();
        assert_eq!(snap.0.last_error.as_deref(), Some("transient open failure"));

        // shutdown() MUST cancel `op_cancel` and finish cleanly without hitting the 3s timeout.
        tokio::time::timeout(Duration::from_millis(500), host.shutdown())
            .await
            .expect("shutdown must cancel in-flight onboarding promptly");
        assert!(op_cancel.is_cancelled());
        op_task.await.unwrap();
    }
}

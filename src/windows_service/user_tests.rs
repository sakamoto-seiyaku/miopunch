//! Cross-platform `tokio::io::duplex` integration tests for User Pipe Conn #1
//! (Control RPC) and Conn #2 (Viewer Media Proxy) — MIOPUNCH-292 (T4).

use std::{
    collections::BTreeSet,
    future::Future,
    io,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use miocube_types::{
    DigestId, NodeId,
    device::DeviceAction,
    host_ipc::{
        AclService, GuestSummary, LocalApiAccessTier, LocalApiErrorCode, ThroughputObservation,
    },
};
use p2panda_core::{Hash, SigningKey};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    desktop_stream::{
        Frame, HeldControls, MouseButton, ViewerAudioEvent, ViewerEvent, ViewerMediaEvent,
        cursor_sync::{CursorShape, CursorShapeKind, CursorUpdate},
    },
    desktop_stream_wire::{
        AudioFrame, AudioHostState, Codec, CtrlAltDelOutcome, DisplayDescriptor, DisplayTopology,
        KeyframeReason, StreamSettings, TargetFps,
    },
    management_auth::NetworkAnchor,
    native_client::{
        ClientError, LinkThroughputMode, LinkThroughputResult, LinkThroughputSample,
        MemberPathKind, NativeClient,
    },
    native_desktop_input::NativeDesktopInput,
    windows_service::{
        agent_bridge::{AgentBridgeHub, ServiceSasDispatcher, run_stream_suspension_coordinator},
        config::ServiceConfig,
        ipc::{
            AuthenticatedCompanion, CliPrivilegeTier, IpcError, ValidatedPipeClient,
            classify_cli_privilege,
        },
        leases::LeaseRegistry,
        user_bridge::{
            ControlAckError, ProxiedViewerAudio, ProxiedViewerInput, ProxiedViewerSession,
            ProxiedViewerVideo, RouteSampler, ServiceLinkLog, UserBridgeHub, UserControlBackend,
            UserControlClient, UserViewerClient, UserViewerOpenFailure, UserViewerSessionOpener,
        },
        user_protocol::{
            DesktopStreamHostStatusDto, LinkThroughputStopReasonDto, MemberLinksDto, MemberPingDto,
            ServiceClipboardSnapshot, ServiceFilesSnapshot, ServiceNodeStage,
            ServiceRuntimeSnapshot, ServiceUiSnapshot, ThroughputResultDto, ThroughputSampleDto,
            UserControlEvent, UserControlRequest, UserControlResponse, UserControlServerMessage,
            UserViewerOpenInfo,
        },
    },
};

fn test_network_anchor() -> NetworkAnchor {
    NetworkAnchor {
        root: SigningKey::generate().verifying_key(),
        genesis: Hash::digest(b"miocube-user-tests-genesis"),
    }
}

fn new_test_agent_hub() -> Arc<AgentBridgeHub> {
    AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Sent, None)
    })))
}

struct MockControlBackend {
    agent_hub: Arc<AgentBridgeHub>,
    data_dir: PathBuf,
    anchor: NetworkAnchor,
    files_enabled: AtomicBool,
    clipboard_enabled: AtomicBool,
    desktop_input_enabled: AtomicBool,
    desktop_stream_host_enabled: AtomicBool,
    force_release_count: AtomicUsize,
    request_count: AtomicUsize,
    allowed_stream_peers: Mutex<Vec<String>>,
}

impl MockControlBackend {
    fn new(agent_hub: Arc<AgentBridgeHub>, data_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            agent_hub,
            data_dir,
            anchor: test_network_anchor(),
            files_enabled: AtomicBool::new(false),
            clipboard_enabled: AtomicBool::new(false),
            desktop_input_enabled: AtomicBool::new(false),
            desktop_stream_host_enabled: AtomicBool::new(false),
            force_release_count: AtomicUsize::new(0),
            request_count: AtomicUsize::new(0),
            allowed_stream_peers: Mutex::new(Vec::new()),
        })
    }
}

impl UserControlBackend for MockControlBackend {
    fn handle_request<'a>(
        &'a self,
        request: UserControlRequest,
        runtime: ServiceRuntimeSnapshot,
        _event_tx: mpsc::Sender<UserControlServerMessage>,
        _conn_cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
        Box::pin(async move {
            self.request_count.fetch_add(1, Ordering::AcqRel);
            match request {
                UserControlRequest::GetUiSnapshot => {
                    let allowed = self
                        .allowed_stream_peers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let snapshot = ServiceUiSnapshot {
                        notifications: Default::default(),
                        runtime,
                        stage: ServiceNodeStage::Ready,
                        node_id: Some(self.anchor.root.to_string()),
                        network_anchor: Some(self.anchor.into()),
                        display_name: Some("Service Host".to_owned()),
                        has_device_alias: true,
                        administrator: true,
                        holds_genesis: true,
                        pairing_code: None,
                        devices: Vec::new(),
                        requests: Vec::new(),
                        links: Some(MemberLinksDto {
                            network: self.anchor.into(),
                            peers: Vec::new(),
                            member_data_relay_enabled: true,
                            member_data_relay_available: true,
                        }),
                        files: Some(ServiceFilesSnapshot {
                            receiving: self.files_enabled.load(Ordering::Acquire),
                            ..Default::default()
                        }),
                        desktop_input: None,
                        desktop_stream: Some(DesktopStreamHostStatusDto {
                            enabled: self.desktop_stream_host_enabled.load(Ordering::Acquire),
                            host_ready: true,
                            allowed,
                            host_muted: self.agent_hub.host_mute_enabled(),
                            host_mute_enabled: self.agent_hub.host_mute_enabled(),
                            ..Default::default()
                        }),
                        clipboard: Some(ServiceClipboardSnapshot::new(
                            {
                                let mut status = crate::clipboard::ClipboardStatus::new(
                                    super::collab_clipboard::companion_capability(true),
                                );
                                status.enabled = self.clipboard_enabled.load(Ordering::Acquire);
                                super::user_protocol::clipboard_status_dto(status)
                            },
                            [],
                        )),
                        last_error: None,
                    };
                    UserControlResponse::UiSnapshot {
                        snapshot: Box::new(snapshot),
                    }
                }
                UserControlRequest::SetFilesEnabled { enabled } => {
                    self.files_enabled.store(enabled, Ordering::Release);
                    UserControlResponse::Ok
                }
                UserControlRequest::RunNetcheck => UserControlResponse::Netcheck(
                    crate::local_api::host_features::run_host_netcheck(None).await,
                ),
                UserControlRequest::SetClipboardEnabled { enabled } => {
                    self.clipboard_enabled.store(enabled, Ordering::Release);
                    UserControlResponse::Ok
                }
                UserControlRequest::SetDesktopInputEnabled { enabled } => {
                    self.desktop_input_enabled.store(enabled, Ordering::Release);
                    UserControlResponse::Ok
                }
                UserControlRequest::ForceReleaseDesktopInput => {
                    self.force_release_desktop_input();
                    UserControlResponse::Ok
                }
                UserControlRequest::SetDesktopStreamHostEnabled { enabled } => {
                    self.desktop_stream_host_enabled
                        .store(enabled, Ordering::Release);
                    UserControlResponse::Ok
                }
                UserControlRequest::SetDesktopStreamAccess { peer, allowed } => {
                    let mut peers = self
                        .allowed_stream_peers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    peers.retain(|p| p != &peer);
                    if allowed {
                        peers.push(peer);
                    }
                    UserControlResponse::Ok
                }
                UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled } => {
                    match self.agent_hub.save_host_mute_pref(&self.data_dir, enabled) {
                        Ok(()) => UserControlResponse::Ok,
                        Err(err) => UserControlResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                UserControlRequest::PingMember { .. } => UserControlResponse::PingResult {
                    ping: MemberPingDto {
                        request_id: 1,
                        network: self.anchor.into(),
                        session_id: Some("sess-1".to_owned()),
                        total_time_us: 4_500,
                        response_time_us: Some(4_200),
                        failure: None,
                    },
                    links: MemberLinksDto {
                        network: self.anchor.into(),
                        peers: Vec::new(),
                        member_data_relay_enabled: true,
                        member_data_relay_available: true,
                    },
                },
                _ => UserControlResponse::Ok,
            }
        })
    }

    fn force_release_desktop_input(&self) {
        self.force_release_count.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, PartialEq)]
enum RecordedInputCall {
    Event(ViewerEvent),
    UpdateSettings(StreamSettings),
    SetAudioEnabled(bool),
    RequestKeyframe {
        media_epoch: u64,
        reason: KeyframeReason,
    },
    ReleaseAndFinish {
        releases: Vec<ViewerEvent>,
    },
}

struct MockProxiedVideo {
    rx: mpsc::Receiver<io::Result<ViewerMediaEvent>>,
}

impl ProxiedViewerVideo for MockProxiedVideo {
    fn next_event<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ViewerMediaEvent>> + Send + 'a>> {
        Box::pin(async move {
            match self.rx.recv().await {
                Some(item) => item,
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mock video channel closed",
                )),
            }
        })
    }
}

struct MockProxiedAudio {
    rx: mpsc::Receiver<io::Result<ViewerAudioEvent>>,
}

impl ProxiedViewerAudio for MockProxiedAudio {
    fn next_event<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ViewerAudioEvent>> + Send + 'a>> {
        Box::pin(async move {
            match self.rx.recv().await {
                Some(item) => item,
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mock audio channel closed",
                )),
            }
        })
    }
}

struct MockProxiedInput {
    tx: mpsc::UnboundedSender<RecordedInputCall>,
}

impl ProxiedViewerInput for MockProxiedInput {
    fn send<'a>(
        &'a mut self,
        event: ViewerEvent,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let _ = self.tx.send(RecordedInputCall::Event(event));
            Ok(())
        })
    }

    fn update_settings<'a>(
        &'a mut self,
        settings: StreamSettings,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let _ = self.tx.send(RecordedInputCall::UpdateSettings(settings));
            Ok(())
        })
    }

    fn set_audio_enabled<'a>(
        &'a mut self,
        enabled: bool,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let _ = self.tx.send(RecordedInputCall::SetAudioEnabled(enabled));
            Ok(())
        })
    }

    fn request_keyframe<'a>(
        &'a mut self,
        media_epoch: u64,
        reason: KeyframeReason,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let _ = self.tx.send(RecordedInputCall::RequestKeyframe {
                media_epoch,
                reason,
            });
            Ok(())
        })
    }

    fn release_and_finish<'a>(
        &'a mut self,
        held: &'a HeldControls,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        let releases: Vec<ViewerEvent> = held.releases().collect();
        Box::pin(async move {
            let _ = self
                .tx
                .send(RecordedInputCall::ReleaseAndFinish { releases });
            Ok(())
        })
    }
}

struct MockViewerHarness {
    video_tx: mpsc::Sender<io::Result<ViewerMediaEvent>>,
    audio_tx: mpsc::Sender<io::Result<ViewerAudioEvent>>,
    input_rx: mpsc::UnboundedReceiver<RecordedInputCall>,
}

struct MockViewerOpener {
    pending: Mutex<Option<ProxiedViewerSession>>,
}

impl MockViewerOpener {
    fn with_session(
        route: Option<(MemberPathKind, Option<u64>)>,
    ) -> (Arc<Self>, MockViewerHarness) {
        let (session, harness) = Self::session(route);
        (
            Arc::new(Self {
                pending: Mutex::new(Some(session)),
            }),
            harness,
        )
    }

    fn session(
        route: Option<(MemberPathKind, Option<u64>)>,
    ) -> (ProxiedViewerSession, MockViewerHarness) {
        let (video_tx, video_rx) = mpsc::channel(32);
        let (audio_tx, audio_rx) = mpsc::channel(32);
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let info = UserViewerOpenInfo {
            rotation: crate::desktop_stream::Rotation::R90,
            session_id: 77,
            media_epoch: 1,
            audio_epoch: 1,
            audio_state: AudioHostState::ProcessLoopback,
            host_muted: false,
            codec: Codec::H264,
            supported_codecs: Vec::new(),
            encoder_name: Some("mediacodec-h264".into()),
            frame_size: (1920, 1080),
            displays: DisplayTopology {
                displays: vec![DisplayDescriptor {
                    id: 1,
                    name: "Primary".to_owned(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    origin_x: 0,
                    origin_y: 0,
                    primary: true,
                    device_name: r"\\.\DISPLAY1".to_owned(),
                }],
                active_display_id: Some(1),
                mode_notice: None,
            },
            initial_route: None,
        };
        let route_sampler = route.map(|pair| {
            Arc::new(move || {
                Box::pin(async move { Some(pair) })
                    as Pin<Box<dyn Future<Output = Option<(MemberPathKind, Option<u64>)>> + Send>>
            }) as RouteSampler
        });
        let session = ProxiedViewerSession {
            inputs: crate::desktop_stream::InputCapabilities::WINDOWS,
            video_capture: crate::desktop_stream::VideoCaptureKind::Dxgi,
            audio_capture: crate::desktop_stream::AudioCaptureKind::WindowsLoopback,
            info,
            video: Box::new(MockProxiedVideo { rx: video_rx }),
            audio: Box::new(MockProxiedAudio { rx: audio_rx }),
            input: Box::new(MockProxiedInput { tx: input_tx }),
            route_sampler,
        };
        (
            session,
            MockViewerHarness {
                video_tx,
                audio_tx,
                input_rx,
            },
        )
    }
}

impl UserViewerSessionOpener for MockViewerOpener {
    fn open<'a>(
        &'a self,
        _peer: p2panda_core::VerifyingKey,
        _settings: StreamSettings,
    ) -> Pin<
        Box<dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .ok_or_else(|| UserViewerOpenFailure {
                    issue: None,
                    message: "mock session already consumed".to_owned(),
                    retryable: false,
                })
        })
    }
}

fn spawn_hub_connection(
    hub: &Arc<UserBridgeHub>,
    pid: u32,
    session_id: u32,
    cancel: CancellationToken,
) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
    spawn_hub_connection_with_identity(hub, pid, session_id, cancel, || {
        AuthenticatedCompanion::for_duplex("S-1-5-21-1-2-3-1000", CliPrivilegeTier::Admin)
    })
}

fn spawn_hub_connection_with_identity(
    hub: &Arc<UserBridgeHub>,
    pid: u32,
    session_id: u32,
    cancel: CancellationToken,
    identity: impl Fn() -> AuthenticatedCompanion + Send + Sync + 'static,
) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let hub = Arc::clone(hub);
    let session_cancel = cancel.child_token();
    let task = tokio::spawn(async move {
        let _ = hub
            .serve_authenticated_connection(
                server_io,
                ValidatedPipeClient { pid, session_id },
                cancel,
                session_cancel,
                || Some(1),
                None,
                |_, _, _| Ok(identity()),
            )
            .await;
    });
    (client_io, task)
}

#[tokio::test]
async fn conn1_privilege_tiers_reject_before_dispatch() {
    use CliPrivilegeTier::{Admin, AuthorizedOperator, ReadOnlyUser};
    use UserControlRequest::*;

    let temp = tempfile::tempdir().unwrap();
    let agent = new_test_agent_hub();
    let backend = MockControlBackend::new(agent.clone(), temp.path().into());
    let hub = UserBridgeHub::new(
        ServiceConfig::new(
            Some("MioCubePrivilegesTest".into()),
            Some(temp.path().into()),
        )
        .unwrap(),
        agent,
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        backend.clone(),
        Arc::new(MockViewerOpener {
            pending: Mutex::new(None),
        }),
    );
    let operator_requests = [
        SuspendDesktopAppsForTrayExit,
        PauseNetwork,
        ResumeNetwork,
        SetLocalServiceEnabled {
            service: AclService::Files,
            enabled: false,
        },
    ];
    let admin_requests = [
        PrepareEncryptedBackup {
            passphrase: "test passphrase".to_owned().into(),
        },
        CreateTeam { alias: None },
        JoinTeam {
            invitation_text: String::new(),
            alias: None,
        },
        StartPairing { alias: None },
        ManageDevice {
            target: String::new(),
            action: DeviceAction::Leave,
        },
        ManageDevice {
            target: String::new(),
            action: DeviceAction::AppointAdministrator,
        },
        LegacyExportRecoveryCard {
            passphrase: Default::default(),
        },
        ExportRecoveryCard {
            passphrase: "test passphrase".to_owned().into(),
        },
        MarkRecoveryExported {
            origin: miocube_types::host_ipc::RecoveryExportOrigin([1; 16]),
        },
        AcknowledgeRecoverySaved,
        RetryAdmission,
        StartLinkThroughput {
            token: 1,
            peer: String::new(),
            mode: LinkThroughputMode::RawTcp4,
        },
        StopLinkThroughput {
            token: 1,
            peer: String::new(),
        },
    ];
    for (pid, tier) in [
        (2001, ReadOnlyUser),
        (2002, AuthorizedOperator),
        (2003, Admin),
    ] {
        let cancel = CancellationToken::new();
        let (io, task) =
            spawn_hub_connection_with_identity(&hub, pid, 1, cancel.clone(), move || {
                AuthenticatedCompanion::for_duplex("S-1-5-21-1-2-3-1000", tier)
            });
        let client = UserControlClient::connect_stream(io, pid, 1).await.unwrap();
        assert!(matches!(
            client.call(GetUiSnapshot).await.unwrap(),
            UserControlResponse::UiSnapshot { .. }
        ));
        assert!(matches!(
            client.call(RunNetcheck).await.unwrap(),
            UserControlResponse::Netcheck(_)
        ));

        for (request, allowed) in operator_requests
            .iter()
            .map(|req| (req, tier != ReadOnlyUser))
            .chain(admin_requests.iter().map(|req| (req, tier == Admin)))
        {
            let before = backend.request_count.load(Ordering::Acquire);
            let response = client.call(request.clone()).await.unwrap();
            if allowed {
                assert!(
                    matches!(response, UserControlResponse::Ok),
                    "{tier:?}: {request:?}"
                );
            } else {
                assert!(
                    matches!(
                        response,
                        UserControlResponse::CodedError { code, message }
                            if code == "permission_denied"
                            && message == "this operation is not permitted for the authenticated caller"
                    ),
                    "{tier:?}: {request:?}"
                );
            }
            assert_eq!(
                backend.request_count.load(Ordering::Acquire),
                before + if allowed { 1 } else { 0 }
            );
        }

        client.disconnect();
        cancel.cancel();
        task.await.unwrap();
    }
}

const OPERATOR_SID: &str = "S-1-5-21-1-2-3-1000";

fn console_companion() -> AuthenticatedCompanion {
    AuthenticatedCompanion {
        sid: OPERATOR_SID.into(),
        request_privilege: Box::new(|operator| {
            Ok(classify_cli_privilege(
                OPERATOR_SID,
                false,
                true,
                1,
                Some(1),
                operator,
            ))
        }),
    }
}

#[tokio::test]
async fn conn1_reloads_the_operator_policy_on_an_existing_connection() {
    async fn assert_ui_tier(client: &UserControlClient, expected: LocalApiAccessTier) {
        let response = client
            .call(UserControlRequest::GetUiSnapshot)
            .await
            .unwrap();
        let UserControlResponse::UiSnapshot { snapshot } = response else {
            panic!("expected UI snapshot, got {response:?}");
        };
        assert_eq!(snapshot.runtime.caller_access_tier, Some(expected));
    }

    let temp = tempfile::tempdir().unwrap();
    let agent = new_test_agent_hub();
    let backend = MockControlBackend::new(agent.clone(), temp.path().into());
    let mut config =
        ServiceConfig::new(Some("MioCubeOperatorTest".into()), Some(temp.path().into())).unwrap();
    config.operator_sid = Some(OPERATOR_SID.into());
    let settings = config.settings_path();
    std::fs::write(&settings, serde_json::to_vec(&config).unwrap()).unwrap();
    let hub = UserBridgeHub::new(
        config,
        agent,
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        backend.clone(),
        Arc::new(MockViewerOpener {
            pending: Mutex::new(None),
        }),
    );
    let cancel = CancellationToken::new();
    let (io, task) =
        spawn_hub_connection_with_identity(&hub, 2004, 1, cancel.clone(), console_companion);
    let client = UserControlClient::connect_stream(io, 2004, 1)
        .await
        .unwrap();
    assert_ui_tier(&client, LocalApiAccessTier::Operator).await;
    assert!(matches!(
        client.call(UserControlRequest::PauseNetwork).await.unwrap(),
        UserControlResponse::Ok
    ));

    // Removing the startup policy must not leave the boot SID authorized.
    std::fs::remove_file(settings).unwrap();
    assert_ui_tier(&client, LocalApiAccessTier::ReadOnly).await;
    assert!(matches!(
        client.force_release_desktop_input().await,
        Err(ControlAckError::Rejected { code, .. }) if code == "permission_denied"
    ));
    assert_eq!(backend.force_release_count.load(Ordering::Acquire), 0);
    assert!(matches!(
        client
            .call(UserControlRequest::SuspendDesktopAppsForTrayExit)
            .await
            .unwrap(),
        UserControlResponse::CodedError { code, .. } if code == "permission_denied"
    ));
    assert!(matches!(
        client.call(UserControlRequest::PauseNetwork).await.unwrap(),
        UserControlResponse::CodedError { code, .. } if code == "permission_denied"
    ));

    let path = temp.path().join("localapi-operator.json");
    for policy in [b"null".as_slice(), b"\"S-1-5-21-1-2-3-1001\"", b"invalid"] {
        std::fs::write(&path, policy).unwrap();
        assert!(matches!(
            client.call(UserControlRequest::PauseNetwork).await.unwrap(),
            UserControlResponse::CodedError { code, .. } if code == "permission_denied"
        ));
    }
    assert_eq!(backend.request_count.load(Ordering::Acquire), 3);
    std::fs::write(path, serde_json::to_vec(OPERATOR_SID).unwrap()).unwrap();
    assert_ui_tier(&client, LocalApiAccessTier::Operator).await;
    client.force_release_desktop_input().await.unwrap();
    assert_eq!(backend.force_release_count.load(Ordering::Acquire), 1);
    assert!(matches!(
        client.call(UserControlRequest::PauseNetwork).await.unwrap(),
        UserControlResponse::Ok
    ));
    assert_eq!(backend.request_count.load(Ordering::Acquire), 5);

    client.disconnect();
    cancel.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn elevated_control_executes_admin_request_without_evicting_companion_lease() {
    let temp = tempfile::tempdir().unwrap();
    let agent = new_test_agent_hub();
    let backend = MockControlBackend::new(agent.clone(), temp.path().into());
    let cfg =
        ServiceConfig::new(Some("MioCubeElevatedTest".into()), Some(temp.path().into())).unwrap();
    let hub = UserBridgeHub::new(
        cfg,
        agent,
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        backend.clone(),
        Arc::new(MockViewerOpener {
            pending: Mutex::new(None),
        }),
    );
    let cancel = CancellationToken::new();

    // 1. Attach an ordinary non-elevated ReadOnly UserCompanion Conn #1.
    let (companion_io, companion_task) =
        spawn_hub_connection_with_identity(&hub, 3001, 1, cancel.clone(), || {
            AuthenticatedCompanion::for_duplex(
                "S-1-5-21-1-2-3-1001",
                CliPrivilegeTier::ReadOnlyUser,
            )
        });
    let companion = UserControlClient::connect_stream(companion_io, 3001, 1)
        .await
        .unwrap();
    assert!(matches!(
        companion
            .call(UserControlRequest::AcknowledgeRecoverySaved)
            .await
            .unwrap(),
        UserControlResponse::CodedError { code, .. } if code == "permission_denied"
    ));

    // 2. Non-admin caller on UserElevatedControl must be rejected at handshake.
    let (unpriv_io, unpriv_task) =
        spawn_hub_connection_with_identity(&hub, 3002, 1, cancel.clone(), || {
            AuthenticatedCompanion::for_duplex(
                "S-1-5-21-1-2-3-1001",
                CliPrivilegeTier::AuthorizedOperator,
            )
        });
    let unpriv_err = UserControlClient::call_elevated_once_stream(
        unpriv_io,
        3002,
        1,
        None,
        UserControlRequest::AcknowledgeRecoverySaved,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(unpriv_err, IpcError::UnauthorizedClient(_)),
        "expected UnauthorizedClient, got {unpriv_err:?}"
    );
    unpriv_task.await.unwrap();

    // 3. Elevated Admin caller runs an allowlisted Admin action without evicting Conn #1.
    let (admin_io, admin_task) =
        spawn_hub_connection_with_identity(&hub, 3003, 1, cancel.clone(), || {
            AuthenticatedCompanion::for_duplex("S-1-5-21-1-2-3-1001", CliPrivilegeTier::Admin)
        });
    let resp = UserControlClient::call_elevated_once_stream(
        admin_io,
        3003,
        1,
        None,
        UserControlRequest::AcknowledgeRecoverySaved,
    )
    .await
    .unwrap();
    assert!(matches!(resp, UserControlResponse::Ok));
    admin_task.await.unwrap();
    assert_eq!(backend.request_count.load(Ordering::Acquire), 1);

    // 4. Elevated Admin caller attempting a disallowed non-elevatable request gets permission_denied.
    let (admin_bad_io, admin_bad_task) =
        spawn_hub_connection_with_identity(&hub, 3004, 1, cancel.clone(), || {
            AuthenticatedCompanion::for_duplex("S-1-5-21-1-2-3-1001", CliPrivilegeTier::Admin)
        });
    let bad_resp = UserControlClient::call_elevated_once_stream(
        admin_bad_io,
        3004,
        1,
        None,
        UserControlRequest::PauseNetwork,
    )
    .await
    .unwrap();
    assert!(matches!(
        bad_resp,
        UserControlResponse::CodedError { code, .. } if code == "permission_denied"
    ));
    admin_bad_task.await.unwrap();

    // 5. The original non-elevated Conn #1 companion must STILL be alive and healthy.
    assert!(!companion.is_closed());
    assert!(matches!(
        companion
            .call(UserControlRequest::GetUiSnapshot)
            .await
            .unwrap(),
        UserControlResponse::UiSnapshot { .. }
    ));
    assert_eq!(backend.request_count.load(Ordering::Acquire), 2);

    companion.disconnect();
    cancel.cancel();
    companion_task.await.unwrap();
}

#[tokio::test]
async fn file_data_requires_the_authenticated_control_sid_before_welcome() {
    use crate::windows_service::ipc::{
        ControlMessage, FrameReader, IPC_VERSION, IpcError, IpcFrame, PipeRole, WRITE_TIMEOUT,
        write_control_with_timeout,
    };

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let leases = LeaseRegistry::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(Some("MioCubeSidTest".into()), Some(dir.path().into())).unwrap(),
        new_test_agent_hub(),
        leases.clone(),
        ServiceLinkLog::Inactive,
        cancel.clone(),
    );
    let (mut foreign, server) = tokio::io::duplex(16 * 1024);
    let rejected = tokio::spawn({
        let hub = hub.clone();
        let cancel = cancel.clone();
        async move {
            hub.serve_authenticated_connection(
                server,
                ValidatedPipeClient {
                    pid: 73,
                    session_id: 1,
                },
                cancel,
                CancellationToken::new(),
                || Some(1),
                None,
                |_, _, _| {
                    Err(IpcError::UnauthorizedClient(
                        "not the active console user SID".into(),
                    ))
                },
            )
            .await
        }
    });
    write_control_with_timeout(
        &mut foreign,
        &ControlMessage::Hello {
            role: PipeRole::UserCompanion,
            pid: 73,
            session_id: 1,
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(matches!(
        FrameReader::new().read_frame(&mut foreign).await.unwrap(),
        IpcFrame::Control(ControlMessage::Shutdown { .. })
    ));
    assert!(matches!(
        rejected.await.unwrap(),
        Err(IpcError::UnauthorizedClient(_))
    ));
    assert!(leases.active_user_companion().is_none());

    let (control, conn1) = hub
        .connect_control_duplex(73, 1, cancel.clone())
        .await
        .unwrap();

    for sid in ["S-1-5-21-1-2-3-1001", "S-1-5-21-1-2-3-1000"] {
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let task = tokio::spawn({
            let hub = hub.clone();
            let cancel = cancel.clone();
            async move {
                hub.serve_authenticated_connection(
                    server,
                    ValidatedPipeClient {
                        pid: 73,
                        session_id: 1,
                    },
                    cancel,
                    CancellationToken::new(),
                    || Some(1),
                    None,
                    |_, _, _| {
                        Ok(AuthenticatedCompanion::for_duplex(
                            sid,
                            CliPrivilegeTier::Admin,
                        ))
                    },
                )
                .await
            }
        });
        // The entire Hello, PID and session are identical; only the token SID changes.
        write_control_with_timeout(
            &mut client,
            &ControlMessage::Hello {
                role: PipeRole::UserFileData,
                pid: 73,
                session_id: 1,
                protocol_version: IPC_VERSION,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        let reply = FrameReader::new().read_frame(&mut client).await.unwrap();
        if sid.ends_with("1001") {
            assert!(matches!(
                reply,
                IpcFrame::Control(ControlMessage::Shutdown { .. })
            ));
            assert!(matches!(
                task.await.unwrap(),
                Err(IpcError::UnauthorizedClient(_))
            ));
            assert!(!hub.file_data_hub().is_attached());
        } else {
            assert!(matches!(
                reply,
                IpcFrame::Control(ControlMessage::Welcome { .. })
            ));
            cancel.cancel();
            task.await.unwrap().unwrap();
        }
    }

    drop(control);
    conn1.await.unwrap().unwrap();
}

#[tokio::test]
async fn control_rpc_conn1_snapshot_ping_and_host_mute_propagation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let log_path = data_dir.join("link-20260417-service.log");
    let log = crate::native_client::LinkLog::start(&log_path).unwrap();
    let config = ServiceConfig::new(Some("MioCubeTestSvc".to_owned()), Some(data_dir.clone()))
        .expect("service config");
    let agent_hub = new_test_agent_hub();
    agent_hub.set_host_mute_enabled(false);
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(Arc::clone(&agent_hub), data_dir.clone());
    let (opener, _harness) = MockViewerOpener::with_session(None);
    let hub = UserBridgeHub::new(
        config,
        Arc::clone(&agent_hub),
        leases.clone(),
        ServiceLinkLog::Live(log.status()),
        Arc::clone(&backend) as Arc<dyn UserControlBackend>,
        opener as Arc<dyn UserViewerSessionOpener>,
    );

    let cancel = CancellationToken::new();
    let (client_io, server_task) = spawn_hub_connection(&hub, 4101, 1, cancel.clone());
    let client = UserControlClient::connect_stream(client_io, 4101, 1)
        .await
        .expect("Conn #1 handshake");

    assert_eq!(leases.active_user_companion(), Some((4101, 1)));

    // Single authoritative UserCompanion per console session: a second Conn #1 on session 1 is rejected.
    let (dup_io, dup_task) = spawn_hub_connection(&hub, 4102, 1, cancel.clone());
    let dup_err = UserControlClient::connect_stream(dup_io, 4102, 1)
        .await
        .err()
        .expect("duplicate companion on same session must fail");
    assert!(
        dup_err.to_string().contains("companion") || dup_err.to_string().contains("unauthorized"),
        "unexpected duplicate companion error: {dup_err}"
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), dup_task).await;

    // Poll UI snapshot and verify runtime info + active service log path.
    let snap = match client
        .call(UserControlRequest::GetUiSnapshot)
        .await
        .expect("GetUiSnapshot")
    {
        UserControlResponse::UiSnapshot { snapshot } => *snapshot,
        other => panic!("unexpected response: {other:?}"),
    };
    assert_eq!(snap.runtime.service_name, "MioCubeTestSvc");
    assert_eq!(
        snap.runtime.link_log.readable_path.as_deref(),
        Some(log_path.as_path())
    );
    assert_eq!(
        snap.runtime.link_log.writer,
        miocube_types::host_ipc::LinkLogWriterState::Recording,
    );
    let UserControlResponse::RedactedLog { text } = client
        .call(UserControlRequest::ExportRedactedServiceLog { max_bytes: None })
        .await
        .unwrap()
    else {
        panic!("expected export of the actual writer's file");
    };
    assert!(text.contains("link-log-started"));
    assert!(!snap.runtime.host_mute_enabled);

    // Service toggles + live host mute propagation to AgentBridgeHub + disk persistence.
    assert!(matches!(
        client
            .call(UserControlRequest::SetFilesEnabled { enabled: true })
            .await
            .expect("SetFilesEnabled"),
        UserControlResponse::Ok
    ));
    assert!(matches!(
        client
            .call(UserControlRequest::SetClipboardEnabled { enabled: true })
            .await
            .expect("SetClipboardEnabled"),
        UserControlResponse::Ok
    ));
    assert!(matches!(
        client
            .call(UserControlRequest::SetDesktopInputEnabled { enabled: true })
            .await
            .expect("SetDesktopInputEnabled"),
        UserControlResponse::Ok
    ));
    assert!(matches!(
        client
            .call(UserControlRequest::SetDesktopStreamHostEnabled { enabled: true })
            .await
            .expect("SetDesktopStreamHostEnabled"),
        UserControlResponse::Ok
    ));
    let peer_key = SigningKey::generate().verifying_key().to_string();
    assert!(matches!(
        client
            .call(UserControlRequest::SetDesktopStreamAccess {
                peer: peer_key.clone(),
                allowed: true,
            })
            .await
            .expect("SetDesktopStreamAccess"),
        UserControlResponse::Ok
    ));
    assert!(matches!(
        client
            .call(UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled: true })
            .await
            .expect("SetDesktopStreamHostMuteEnabled"),
        UserControlResponse::Ok
    ));
    assert!(
        agent_hub.host_mute_enabled(),
        "host_mute_enabled must propagate live into AgentBridgeHub"
    );
    let reloaded_hub = new_test_agent_hub();
    reloaded_hub.set_host_mute_enabled(false);
    reloaded_hub.load_host_mute_pref_from_data_dir(&data_dir);
    assert!(
        reloaded_hub.host_mute_enabled(),
        "host_mute_enabled must persist in service data_dir"
    );

    // Priority bypass ForceReleaseDesktopInput.
    assert!(matches!(
        client
            .call(UserControlRequest::ForceReleaseDesktopInput)
            .await
            .expect("ForceReleaseDesktopInput"),
        UserControlResponse::Ok
    ));
    assert_eq!(backend.force_release_count.load(Ordering::Acquire), 1);

    // Ping.
    let ping = client
        .call(UserControlRequest::PingMember {
            peer: peer_key.clone(),
        })
        .await
        .expect("PingMember");
    assert!(matches!(
        ping,
        UserControlResponse::PingResult {
            ping: MemberPingDto {
                response_time_us: Some(4_200),
                ..
            },
            ..
        }
    ));

    // Sanitized diagnostics snapshot reflects active companion & runtime metadata.
    let diag = match client
        .call(UserControlRequest::GetDiagnosticsSnapshot)
        .await
        .expect("GetDiagnosticsSnapshot")
    {
        UserControlResponse::DiagnosticsSnapshot { snapshot } => snapshot,
        other => panic!("unexpected diagnostics response: {other:?}"),
    };
    assert_eq!(diag.active_companion_pid, Some(4101));
    assert_eq!(diag.runtime.link_log.readable_path, Some(log_path));
    assert!(diag.runtime.host_mute_enabled);

    // Disconnect Conn #1 -> lease released -> a new companion can cleanly re-attach!
    client.disconnect();
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    assert_eq!(leases.active_user_companion(), None);

    let (reattach_io, reattach_task) = spawn_hub_connection(&hub, 4199, 1, cancel.clone());
    let reattached = UserControlClient::connect_stream(reattach_io, 4199, 1)
        .await
        .expect("re-attach after UI exit must succeed");
    assert_eq!(leases.active_user_companion(), Some((4199, 1)));
    let snap2 = match reattached
        .call(UserControlRequest::GetUiSnapshot)
        .await
        .expect("re-attached GetUiSnapshot")
    {
        UserControlResponse::UiSnapshot { snapshot } => *snapshot,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(snap2.files.as_ref().expect("files").receiving);
    assert!(
        snap2
            .clipboard
            .as_ref()
            .expect("clipboard")
            .clipboard_status
            .enabled
    );
    let stream2 = snap2.desktop_stream.as_ref().expect("desktop_stream");
    assert!(stream2.enabled);
    assert!(stream2.host_muted);
    assert!(stream2.host_mute_enabled);

    reattached.disconnect();
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), reattach_task).await;
}

#[tokio::test]
async fn conn1_throughput_reserves_before_ack_and_stops_only_its_own_run() {
    use crate::native_link_throughput::tests::admitted_pair;
    use futures_util::FutureExt;
    use tokio::time::timeout;

    let (dir, sender, receiver) = admitted_pair().await;
    let shutdown = CancellationToken::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(Some("MioCubeThroughput".into()), Some(dir.path().into())).unwrap(),
        new_test_agent_hub(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(sender.clone())).await;
    let peer = receiver.address().id;
    let peer_key = peer.to_string();
    let start = |token, mode| UserControlRequest::StartLinkThroughput {
        token,
        peer: peer_key.clone(),
        mode,
    };
    let stop = |token| UserControlRequest::StopLinkThroughput {
        token,
        peer: peer_key.clone(),
    };

    // No yield on this current-thread runtime until after Stop. Run the real
    // dispatcher synchronously so the spawned worker cannot claim a late slot.
    let conn = CancellationToken::new();
    let (tx, mut rx) = mpsc::channel(16);
    let dispatch = |request| {
        host.handle_request(request, hub.runtime_snapshot(), tx.clone(), conn.clone())
            .now_or_never()
            .expect("admission and stop must be synchronous")
    };
    let mode = LinkThroughputMode::Channel1;
    assert!(matches!(dispatch(start(1, mode)), UserControlResponse::Ok));
    assert!(matches!(
        dispatch(start(2, mode)),
        UserControlResponse::CodedError { code, .. } if code == "busy"
    ));
    assert!(matches!(dispatch(stop(1)), UserControlResponse::Ok));
    let first = timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
    assert!(matches!(
        first,
        Some(UserControlServerMessage::Event {
            event: UserControlEvent::ThroughputFinished { token: 1, result, .. }
        }) if result.stop_reason == LinkThroughputStopReasonDto::ManualStop
            && result.bytes == 0 && result.failure.is_none()
    ));
    assert!(matches!(dispatch(start(2, mode)), UserControlResponse::Ok));
    assert!(matches!(dispatch(stop(1)), UserControlResponse::Ok));
    let (foreign, _foreign_rx) = mpsc::channel(1);
    host.handle_request(
        stop(2),
        hub.runtime_snapshot(),
        foreign,
        CancellationToken::new(),
    )
    .now_or_never()
    .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(8), rx.recv()).await.unwrap(),
        Some(UserControlServerMessage::Event {
            event: UserControlEvent::ThroughputSample { token: 2, sample, .. }
        }) if sample.total_bytes > 0
    ));
    assert!(matches!(dispatch(stop(2)), UserControlResponse::Ok));
    loop {
        let msg = timeout(Duration::from_secs(8), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let UserControlServerMessage::Event {
            event: UserControlEvent::ThroughputFinished { token, result, .. },
        } = msg
        {
            assert_eq!(token, 2);
            assert_eq!(result.stop_reason, LinkThroughputStopReasonDto::ManualStop);
            assert!(result.bytes > 0);
            break;
        }
    }
    assert!(matches!(
        dispatch(start(1, mode)),
        UserControlResponse::Error { .. }
    ));
    conn.cancel();

    let (io, server) = spawn_hub_connection(&hub, 4103, 1, shutdown.clone());
    let client = UserControlClient::connect_stream(io, 4103, 1)
        .await
        .unwrap();
    for (token, mode) in [
        (42, LinkThroughputMode::RawTcp4),
        (43, LinkThroughputMode::Channel1),
        (44, LinkThroughputMode::RawTcp1),
        (45, LinkThroughputMode::Channel4),
    ] {
        let mut events = client.subscribe_throughput(&peer_key, token).unwrap();
        assert!(matches!(
            client
                .call(start(token, mode))
                .await
                .expect("StartLinkThroughput"),
            UserControlResponse::Ok
        ));
        let UserControlEvent::ThroughputSample {
            token: live_token,
            peer,
            sample,
        } = timeout(Duration::from_secs(8), events.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected live sample");
        };
        assert_eq!((live_token, &peer), (token, &peer_key));
        assert_eq!((sample.mode, sample.streams), (mode, mode.streams()));
        assert!(sample.total_bytes > 0);
        assert!(matches!(
            client.call(stop(token)).await.unwrap(),
            UserControlResponse::Ok
        ));
        loop {
            let event = timeout(Duration::from_secs(8), events.recv())
                .await
                .unwrap()
                .expect("finish before disconnect");
            if let UserControlEvent::ThroughputFinished {
                token: final_token,
                peer,
                result,
            } = event
            {
                assert_eq!((final_token, &peer), (token, &peer_key));
                assert_eq!((result.mode, result.streams), (mode, mode.streams()));
                assert_eq!(result.stop_reason, LinkThroughputStopReasonDto::ManualStop);
                assert!(result.bytes >= sample.total_bytes);
                assert!(events.recv().await.is_none());
                break;
            }
        }
    }

    let mut events = client.subscribe_throughput(&peer_key, 46).unwrap();
    assert!(matches!(
        client.call(start(46, mode)).await.unwrap(),
        UserControlResponse::Ok
    ));
    drop(client);
    timeout(Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            assert!(matches!(event, UserControlEvent::ThroughputSample { .. }));
        }
        server.await.unwrap();
        while sender.reserve_link_throughput(peer, mode).is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropping Conn #1 must cancel its reservation");
    drop(sender);
    host.shutdown().await;
    Arc::try_unwrap(receiver)
        .ok()
        .unwrap()
        .close()
        .await
        .unwrap();
}

#[tokio::test]
async fn conn1_finish_survives_a_full_mailbox_and_later_sample_flood() {
    use crate::windows_service::{
        ipc::{
            ControlMessage, IPC_VERSION, WRITE_TIMEOUT, write_control_with_timeout,
            write_json_frame_with_timeout,
        },
        user_protocol::USER_CONTROL_EVENT_CAPACITY,
    };

    let (io, mut wire) = tokio::io::duplex(16 * 1024);
    write_control_with_timeout(
        &mut wire,
        &ControlMessage::Welcome {
            service_name: "MioCubeEvents".into(),
            service_pid: std::process::id(),
            active_console_session: Some(1),
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let client = UserControlClient::connect_stream(io, 4104, 1)
        .await
        .unwrap();
    let peer_key = SigningKey::generate().verifying_key().to_string();
    for (token, mode) in [
        (42, LinkThroughputMode::RawTcp4),
        (43, LinkThroughputMode::Channel1),
        (44, LinkThroughputMode::RawTcp1),
        (45, LinkThroughputMode::Channel4),
    ] {
        let mut events = client.subscribe_throughput(&peer_key, token).unwrap();
        let other = token + 100;
        let mut later = client.subscribe_throughput(&peer_key, other).unwrap();
        let observation = |current| {
            if mode.is_raw_tcp() {
                ThroughputObservation::RawTcp
            } else {
                ThroughputObservation::MemberChannel {
                    path_kind: Some(MemberPathKind::Direct),
                    rtt_us: Some(3_500),
                    lost_packets_delta: Some(0),
                    congestion_events_delta: Some(1),
                    path_switches: 1,
                    current_consecutive_pto: Some(current),
                    peak_consecutive_pto: Some(2),
                }
            }
        };
        let sample = ThroughputSampleDto {
            mode,
            streams: mode.streams(),
            elapsed_ms: 1000,
            interval_ms: 1000,
            interval_bytes: 50_000_000,
            total_bytes: 50_000_000,
            mb_per_sec: 50.0,
            mbps: 400.0,
            avg_mb_per_sec: 50.0,
            avg_mbps: 400.0,
            observation: observation(2),
        };
        let result = ThroughputResultDto {
            provenance: miocube_types::host_ipc::ThroughputProvenance::ConfirmedSummary,
            mode,
            streams: mode.streams(),
            bytes: 50_000_000,
            elapsed_ms: 1000,
            mb_per_sec: 50.0,
            mbps: 400.0,
            observation: Some(observation(0)),
            stop_reason: LinkThroughputStopReasonDto::Completed,
            failure: None,
            detail: None,
        };
        let tick = |token| UserControlServerMessage::Event {
            event: UserControlEvent::ThroughputSample {
                token,
                peer: peer_key.clone(),
                sample: sample.clone(),
            },
        };
        let finish = UserControlServerMessage::Event {
            event: UserControlEvent::ThroughputFinished {
                token,
                peer: peer_key.clone(),
                result: result.clone(),
            },
        };
        for _ in 0..=USER_CONTROL_EVENT_CAPACITY {
            write_json_frame_with_timeout(&mut wire, &tick(token), WRITE_TIMEOUT)
                .await
                .unwrap();
        }
        write_json_frame_with_timeout(&mut wire, &finish, WRITE_TIMEOUT)
            .await
            .unwrap();
        for _ in 0..=USER_CONTROL_EVENT_CAPACITY {
            write_json_frame_with_timeout(&mut wire, &tick(other), WRITE_TIMEOUT)
                .await
                .unwrap();
            assert!(matches!(
                later.recv().await,
                Some(UserControlEvent::ThroughputSample { .. })
            ));
        }
        // The reader has routed more than a full broadcast window since finish.
        let UserControlEvent::ThroughputSample {
            token: live_token,
            peer,
            sample,
        } = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected live sample");
        };
        assert_eq!((live_token, &peer), (token, &peer_key));
        for _ in 1..USER_CONTROL_EVENT_CAPACITY {
            assert!(matches!(
                events.recv().await,
                Some(UserControlEvent::ThroughputSample { .. })
            ));
        }
        let expected = result;
        let UserControlEvent::ThroughputFinished {
            token: final_token,
            peer,
            result,
        } = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected throughput result");
        };
        assert_eq!((final_token, &peer), (token, &peer_key));
        assert_eq!(result, expected);
        assert_eq!(result.stop_reason, LinkThroughputStopReasonDto::Completed);
        assert!(events.recv().await.is_none());
        let live = LinkThroughputSample::from(sample.clone());
        let finished = LinkThroughputResult::from(result.clone());
        assert_eq!(ThroughputSampleDto::from(&live), sample);
        assert_eq!(ThroughputResultDto::from(&finished), result);
        assert_eq!((live.mode, live.streams), (mode, mode.streams()));
        assert_eq!((finished.mode, finished.streams), (mode, mode.streams()));
        assert_eq!(live.total_bytes, 50_000_000);
        assert_eq!(finished.bytes, live.total_bytes);
        for (observation, current) in [(live.observation, 2), (finished.observation.unwrap(), 0)] {
            if mode.is_raw_tcp() {
                assert_eq!(
                    serde_json::to_value(observation).unwrap(),
                    serde_json::json!({"transport": "raw_tcp"})
                );
            } else {
                assert_eq!(
                    observation,
                    ThroughputObservation::MemberChannel {
                        path_kind: Some(MemberPathKind::Direct),
                        rtt_us: Some(3_500),
                        lost_packets_delta: Some(0),
                        congestion_events_delta: Some(1),
                        path_switches: 1,
                        current_consecutive_pto: Some(current),
                        peak_consecutive_pto: Some(2),
                    }
                );
            }
        }
    }

    assert!(!client.is_closed());
}

fn start_viewer_input(hub: &UserBridgeHub, cancel: &CancellationToken) -> Arc<NativeDesktopInput> {
    let input = NativeDesktopInput::open(hub.config().data_dir.join("desktop-input.json")).unwrap();
    tokio::spawn(run_stream_suspension_coordinator(
        hub.leases().clone(),
        input.clone(),
        cancel.child_token(),
    ));
    input
}

async fn expect_viewer_input_restored(leases: &LeaseRegistry, input: &NativeDesktopInput) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !leases.suspended_peers().is_empty()
            || !input.status().suspended_for_stream.is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("window teardown must restore native edge crossing");
}

#[tokio::test]
async fn viewer_window_cancellation_failed_open_and_late_close_are_generation_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let agent = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let hub = UserBridgeHub::new(
        ServiceConfig::new(Some("MioCubeWindowTest".into()), Some(temp.path().into())).unwrap(),
        agent.clone(),
        leases.clone(),
        ServiceLinkLog::Inactive,
        MockControlBackend::new(agent, temp.path().into()),
        Arc::new(MockViewerOpener {
            pending: Mutex::new(None),
        }),
    );
    let cancel = CancellationToken::new();
    let (io, task) = spawn_hub_connection(&hub, 5100, 1, cancel.clone());
    let ctrl = UserControlClient::connect_stream(io, 5100, 1)
        .await
        .unwrap();
    let peer = SigningKey::generate().verifying_key();
    let other = SigningKey::generate().verifying_key();

    // Without a native coordinator, registration alone must not open the window.
    let mut changes = leases.subscribe();
    let pending = {
        let ctrl = ctrl.clone();
        tokio::spawn(async move { ctrl.acquire_viewer_input(*peer.as_bytes()).await })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while !leases.is_input_suspended_for(peer.as_bytes()) {
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        ctrl.call(UserControlRequest::GetDiagnosticsSnapshot)
            .await
            .unwrap(),
        UserControlResponse::DiagnosticsSnapshot { snapshot }
            if snapshot.suspended_peers == vec![peer.to_string()]
    ));
    assert!(!pending.is_finished());
    pending.abort();
    assert!(pending.await.is_err());
    let native = start_viewer_input(&hub, &cancel);
    expect_viewer_input_restored(&leases, &native).await;

    // Failed window creation: the guard goes out of scope before any media dial.
    {
        let _window = ctrl.acquire_viewer_input(*peer.as_bytes()).await.unwrap();
        assert_eq!(native.status().suspended_for_stream, BTreeSet::from([peer]));
    }
    expect_viewer_input_restored(&leases, &native).await;

    let older = ctrl.acquire_viewer_input(*peer.as_bytes()).await.unwrap();
    let newer = ctrl.acquire_viewer_input(*peer.as_bytes()).await.unwrap();
    drop(older);
    // A subsequent Conn #1 request is a FIFO barrier for the old close.
    ctrl.call(UserControlRequest::GetDiagnosticsSnapshot)
        .await
        .unwrap();
    assert_eq!(leases.total_lease_count(), 2);
    assert!(leases.is_input_suspended_for(peer.as_bytes()));
    assert!(!leases.is_input_suspended_for(other.as_bytes()));
    assert_eq!(native.status().suspended_for_stream, BTreeSet::from([peer]));
    drop(newer);
    expect_viewer_input_restored(&leases, &native).await;
    ctrl.disconnect();
    task.await.unwrap();
    cancel.cancel();
}

#[tokio::test]
async fn conn2_view_only_preserves_presentation_without_forwarding_controls() {
    use crate::desktop_stream::ViewerCapabilities;
    use miocube_types::desktop_stream::ViewerInputIntent;

    struct ViewOnlyOpener(Arc<MockViewerOpener>);
    impl UserViewerSessionOpener for ViewOnlyOpener {
        fn open<'a>(
            &'a self,
            _: p2panda_core::VerifyingKey,
            _: StreamSettings,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            panic!("must not open an interactive session");
        }

        fn open_with_capabilities<'a>(
            &'a self,
            peer: p2panda_core::VerifyingKey,
            settings: StreamSettings,
            _: ViewerCapabilities,
            intent: ViewerInputIntent,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            assert_eq!(intent, ViewerInputIntent::ViewOnly);
            self.0.open(peer, settings)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().to_path_buf();
    let config = ServiceConfig::new(Some("MioCubeViewOnly".into()), Some(data.clone())).unwrap();
    let agent = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(agent.clone(), data);
    let (opener, mut harness) = MockViewerOpener::with_session(None);
    let hub = UserBridgeHub::new(
        config,
        agent,
        leases.clone(),
        ServiceLinkLog::Inactive,
        backend,
        Arc::new(ViewOnlyOpener(opener)),
    );
    let cancel = CancellationToken::new();
    let (control_io, control_task) = spawn_hub_connection(&hub, 5099, 1, cancel.clone());
    let control = UserControlClient::connect_stream(control_io, 5099, 1)
        .await
        .unwrap();
    let (viewer_io, viewer_task) = spawn_hub_connection(&hub, 5099, 1, cancel.clone());
    let peer = SigningKey::generate().verifying_key();
    let viewer = UserViewerClient::open_stream_with_intent(
        viewer_io,
        5099,
        1,
        peer.to_string(),
        StreamSettings::default(),
        ViewerInputIntent::ViewOnly,
    )
    .await
    .unwrap();
    let epoch = viewer.info().media_epoch;
    assert_eq!(leases.total_lease_count(), 1);
    let (mut video, mut input, _audio, _route) = viewer.into_parts();

    harness
        .video_tx
        .send(Ok(ViewerMediaEvent::Frame {
            media_epoch: epoch,
            frame: Frame {
                sequence: 1,
                capture_us: 0,
                random_access: true,
                data: vec![1, 2, 3],
            },
        }))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), video.next_event()).await.unwrap().unwrap(),
        ViewerMediaEvent::Frame { media_epoch, .. } if media_epoch == epoch
    ));
    for event in [
        ViewerEvent::Key {
            usage: 4,
            down: true,
        },
        ViewerEvent::SendCtrlAltDel,
        ViewerEvent::ReleaseInput,
        ViewerEvent::Presented {
            media_epoch: epoch,
            sequence: 1,
        },
    ] {
        input.send(event).await.unwrap();
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
            .await
            .unwrap(),
        Some(RecordedInputCall::Event(ViewerEvent::Presented {
            media_epoch: epoch,
            sequence: 1
        }))
    );
    input
        .release_and_finish(&HeldControls::default())
        .await
        .unwrap();
    viewer_task.await.unwrap();
    control.disconnect();
    cancel.cancel();
    control_task.await.unwrap();
}

#[tokio::test]
async fn viewer_presented_flood_coalesces_without_filling_input_queue_or_starving_controls() {
    use tokio::sync::oneshot;

    struct GatedProxiedInput {
        tx: mpsc::UnboundedSender<RecordedInputCall>,
        entered_tx: Option<oneshot::Sender<()>>,
        release_rx: Option<oneshot::Receiver<()>>,
    }

    impl ProxiedViewerInput for GatedProxiedInput {
        fn send<'a>(
            &'a mut self,
            event: ViewerEvent,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
            Box::pin(async move {
                if let Some(entered_tx) = self.entered_tx.take() {
                    let _ = entered_tx.send(());
                }
                if let Some(release_rx) = self.release_rx.take() {
                    let _ = release_rx.await;
                }
                let _ = self.tx.send(RecordedInputCall::Event(event));
                Ok(())
            })
        }

        fn update_settings<'a>(
            &'a mut self,
            settings: StreamSettings,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
            Box::pin(async move {
                let _ = self.tx.send(RecordedInputCall::UpdateSettings(settings));
                Ok(())
            })
        }

        fn set_audio_enabled<'a>(
            &'a mut self,
            enabled: bool,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
            Box::pin(async move {
                let _ = self.tx.send(RecordedInputCall::SetAudioEnabled(enabled));
                Ok(())
            })
        }

        fn request_keyframe<'a>(
            &'a mut self,
            media_epoch: u64,
            reason: KeyframeReason,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
            Box::pin(async move {
                let _ = self.tx.send(RecordedInputCall::RequestKeyframe {
                    media_epoch,
                    reason,
                });
                Ok(())
            })
        }

        fn release_and_finish<'a>(
            &'a mut self,
            held: &'a HeldControls,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
            let releases: Vec<ViewerEvent> = held.releases().collect();
            Box::pin(async move {
                let _ = self
                    .tx
                    .send(RecordedInputCall::ReleaseAndFinish { releases });
                Ok(())
            })
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let config = ServiceConfig::new(
        Some("MioCubePresentedCoalesce".to_owned()),
        Some(data_dir.clone()),
    )
    .expect("service config");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(Arc::clone(&agent_hub), data_dir);
    let (mut session, _harness) = MockViewerOpener::session(None);
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    session.input = Box::new(GatedProxiedInput {
        tx: input_tx,
        entered_tx: Some(entered_tx),
        release_rx: Some(release_rx),
    });
    let opener = Arc::new(MockViewerOpener {
        pending: Mutex::new(Some(session)),
    });
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases.clone(),
        ServiceLinkLog::Inactive,
        backend as Arc<dyn UserControlBackend>,
        opener as Arc<dyn UserViewerSessionOpener>,
    );

    let cancel = CancellationToken::new();
    let (ctrl_io, ctrl_task) = spawn_hub_connection(&hub, 5113, 1, cancel.clone());
    let ctrl_client = UserControlClient::connect_stream(ctrl_io, 5113, 1)
        .await
        .expect("Conn #1 connect");
    let peer_vk = SigningKey::generate().verifying_key();
    let native = start_viewer_input(&hub, &cancel);
    let window = ctrl_client
        .acquire_viewer_input(*peer_vk.as_bytes())
        .await
        .expect("acquire viewer input");
    let (viewer_io, viewer_task) = spawn_hub_connection(&hub, 5113, 1, cancel.clone());
    let viewer = UserViewerClient::open_stream(
        viewer_io,
        5113,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .expect("Conn #2 open_stream");
    let epoch = viewer.info().media_epoch;
    let (video, mut input, audio, _route_rx) = viewer.into_parts();

    // Stall the upstream writer task inside `ProxiedViewerInput::send`.
    input
        .send(ViewerEvent::KeepAlive)
        .await
        .expect("send initial keepalive");
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("upstream task did not enter send")
        .expect("entered_tx dropped");

    // Flood far more `Presented` updates than `up_tx`'s bounded capacity (64),
    // interleaved with regular input and a keyframe request while upstream is blocked.
    const PRESENTED_FLOOD: u64 = 256;
    for seq in 1..=128 {
        input
            .send(ViewerEvent::Presented {
                media_epoch: epoch,
                sequence: seq,
            })
            .await
            .expect("Presented flood must not fail or close Conn #2");
    }
    input
        .send(ViewerEvent::Key {
            usage: 4,
            down: true,
        })
        .await
        .expect("key down during Presented flood");
    input
        .send(ViewerEvent::Key {
            usage: 4,
            down: false,
        })
        .await
        .expect("key up during Presented flood");
    input
        .request_keyframe(epoch, KeyframeReason::Explicit)
        .await
        .expect("request_keyframe during Presented flood");
    for seq in 129..=PRESENTED_FLOOD {
        input
            .send(ViewerEvent::Presented {
                media_epoch: epoch,
                sequence: seq,
            })
            .await
            .expect("second Presented flood must not fail or close Conn #2");
    }

    // Give the local duplex pipe loop a brief window to ingest the flood while upstream is stalled.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !viewer_task.is_finished(),
        "Presented flood must not tear down Conn #2 with upstream queue full"
    );

    // Unblock upstream `send` and verify ordered controls + coalesced latest `Presented`.
    release_tx.send(()).expect("release upstream gate");

    let mut saw_keepalive = false;
    let mut saw_key_down = false;
    let mut saw_key_up = false;
    let mut saw_keyframe = false;
    let mut presented_seqs = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(saw_keepalive
            && saw_key_down
            && saw_key_up
            && saw_keyframe
            && presented_seqs.last() == Some(&PRESENTED_FLOOD))
        {
            let call = input_rx
                .recv()
                .await
                .expect("upstream input channel unexpectedly closed");
            match call {
                RecordedInputCall::Event(ViewerEvent::KeepAlive) => saw_keepalive = true,
                RecordedInputCall::Event(ViewerEvent::Key {
                    usage: 4,
                    down: true,
                }) => saw_key_down = true,
                RecordedInputCall::Event(ViewerEvent::Key {
                    usage: 4,
                    down: false,
                }) => saw_key_up = true,
                RecordedInputCall::RequestKeyframe {
                    media_epoch,
                    reason: KeyframeReason::Explicit,
                } if media_epoch == epoch => saw_keyframe = true,
                RecordedInputCall::Event(ViewerEvent::Presented {
                    media_epoch,
                    sequence,
                }) => {
                    assert_eq!(media_epoch, epoch);
                    presented_seqs.push(sequence);
                }
                other => panic!("unexpected upstream input call: {other:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for unblocked controls and coalesced Presented");

    assert_eq!(presented_seqs.last(), Some(&PRESENTED_FLOOD));
    assert!(
        presented_seqs.len() < 64,
        "expected Presented flood ({PRESENTED_FLOOD}) to coalesce, got {} deliveries: {presented_seqs:?}",
        presented_seqs.len()
    );

    let held = HeldControls::default();
    input
        .release_and_finish(&held)
        .await
        .expect("release_and_finish after Presented flood");
    drop(video);
    drop(audio);
    drop(input);
    tokio::time::timeout(Duration::from_secs(2), viewer_task)
        .await
        .expect("viewer_task timed out")
        .expect("viewer_task panicked");
    drop(window);
    expect_viewer_input_restored(&leases, &native).await;
    ctrl_client.disconnect();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), ctrl_task)
        .await
        .expect("ctrl_task timed out")
        .expect("ctrl_task panicked");
}

#[tokio::test]
async fn viewer_conn2_coexists_with_conn1_and_roundtrips_media_audio_cursor_and_ctrl_alt_del() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let config = ServiceConfig::new(Some("MioCubeViewerSvc".to_owned()), Some(data_dir.clone()))
        .expect("service config");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(Arc::clone(&agent_hub), data_dir);
    let (opener, mut harness) =
        MockViewerOpener::with_session(Some((MemberPathKind::Direct, Some(4))));
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases.clone(),
        ServiceLinkLog::Inactive,
        backend as Arc<dyn UserControlBackend>,
        opener as Arc<dyn UserViewerSessionOpener>,
    );

    let cancel = CancellationToken::new();
    // Keep Conn #1 active on session 1 while opening Conn #2 on the SAME session 1!
    let (ctrl_io, ctrl_task) = spawn_hub_connection(&hub, 5101, 1, cancel.clone());
    let ctrl_client = UserControlClient::connect_stream(ctrl_io, 5101, 1)
        .await
        .expect("Conn #1 connect");
    assert_eq!(leases.active_user_companion(), Some((5101, 1)));

    let peer_vk = SigningKey::generate().verifying_key();
    let native = start_viewer_input(&hub, &cancel);
    let window = ctrl_client
        .acquire_viewer_input(*peer_vk.as_bytes())
        .await
        .unwrap();
    assert!(native.status().suspended_for_stream.contains(&peer_vk));
    let (viewer_io, viewer_task) = spawn_hub_connection(&hub, 5101, 1, cancel.clone());
    let viewer = UserViewerClient::open_stream(
        viewer_io,
        5101,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .expect("Conn #2 open_stream must coexist with Conn #1");

    assert_eq!(leases.total_lease_count(), 2, "Conn #2 owns no leases");
    assert_eq!(viewer.info().codec, Codec::H264);
    assert_eq!(viewer.info().frame_size, (1920, 1080));

    let (mut video, mut input, mut audio, mut route_rx) = viewer.into_parts();

    // 1. Multi-fragment encoded video frame (> 150 KiB exercises 64 KiB fragmentation + reassembly).
    let large_payload: Vec<u8> = (0..(180 * 1024)).map(|i| (i % 251) as u8).collect();
    harness
        .video_tx
        .send(Ok(ViewerMediaEvent::Frame {
            media_epoch: 1,
            frame: Frame {
                sequence: 7,
                capture_us: 123_456,
                random_access: true,
                data: large_payload.clone(),
            },
        }))
        .await
        .expect("send large video frame");

    let ev = tokio::time::timeout(Duration::from_secs(3), video.next_event())
        .await
        .expect("receive video timeout")
        .expect("receive video event");
    match ev {
        ViewerMediaEvent::Frame { media_epoch, frame } => {
            assert_eq!(media_epoch, 1);
            assert_eq!(frame.sequence, 7);
            assert!(frame.random_access);
            assert_eq!(frame.capture_us, 123_456);
            assert_eq!(frame.data, large_payload);
        }
        other => panic!("expected fragmented video Frame, got {other:?}"),
    }

    // 2. Cursor update with RGBA shape.
    let cursor = CursorUpdate {
        visible: true,
        shape: Some(CursorShape {
            kind: CursorShapeKind::Color,
            width: 2,
            height: 2,
            pitch: 8,
            hotspot_x: 1,
            hotspot_y: 1,
            data: vec![0xAA; 16],
        }),
        clear_shape: false,
    };
    harness
        .video_tx
        .send(Ok(ViewerMediaEvent::Cursor(cursor.clone())))
        .await
        .expect("send cursor");
    let ev = tokio::time::timeout(Duration::from_secs(2), video.next_event())
        .await
        .expect("cursor timeout")
        .expect("cursor event");
    assert_eq!(ev, ViewerMediaEvent::Cursor(cursor));

    // 3. Display topology + CtrlAltDelResult feedback.
    let displays = vec![DisplayDescriptor {
        id: 2,
        name: "Secondary".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 120,
        origin_x: 1920,
        origin_y: 0,
        primary: false,
        device_name: r"\\.\DISPLAY2".to_owned(),
    }];
    harness
        .video_tx
        .send(Ok(ViewerMediaEvent::DisplaysUpdated {
            displays: displays.clone(),
            active_display_id: Some(2),
            mode_notice: Some("switched".to_owned()),
        }))
        .await
        .expect("send displays");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), video.next_event())
            .await
            .expect("displays timeout")
            .expect("displays event"),
        ViewerMediaEvent::DisplaysUpdated {
            displays,
            active_display_id: Some(2),
            mode_notice: Some("switched".to_owned()),
        }
    );

    harness
        .video_tx
        .send(Ok(ViewerMediaEvent::CtrlAltDelResult {
            outcome: CtrlAltDelOutcome::Sent,
            detail: None,
        }))
        .await
        .expect("send CtrlAltDelResult");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), video.next_event())
            .await
            .expect("cad timeout")
            .expect("cad event"),
        ViewerMediaEvent::CtrlAltDelResult {
            outcome: CtrlAltDelOutcome::Sent,
            detail: None,
        }
    );

    // Hide releases controls. Audio keeps its own lifecycle.
    input.set_video_paused(true).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
            .await
            .unwrap(),
        Some(RecordedInputCall::Event(ViewerEvent::ReleaseInput))
    );

    // 4. Opus audio frame + AudioHostState update.
    let opus_frame = AudioFrame::opus(9, 20_000, vec![0x11, 0x22, 0x33, 0x44]);
    harness
        .audio_tx
        .send(Ok(ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: opus_frame.clone(),
        }))
        .await
        .expect("send audio");
    let aev = tokio::time::timeout(Duration::from_secs(2), audio.next_event())
        .await
        .expect("audio timeout")
        .expect("audio event");
    assert_eq!(
        aev,
        ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: opus_frame,
        }
    );

    harness
        .audio_tx
        .send(Ok(ViewerAudioEvent::StateChanged {
            state: AudioHostState::ProcessLoopback,
            host_muted: true,
        }))
        .await
        .expect("send audio state");
    let aev2 = tokio::time::timeout(Duration::from_secs(2), audio.next_event())
        .await
        .expect("audio state timeout")
        .expect("audio state event");
    assert_eq!(
        aev2,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::ProcessLoopback,
            host_muted: true,
        }
    );
    assert!(audio.host_muted());

    // Repeated visibility events must not request two IDRs.
    input.set_video_paused(false).await.unwrap();
    input.set_video_paused(false).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
            .await
            .unwrap(),
        Some(RecordedInputCall::RequestKeyframe {
            media_epoch: 1,
            reason: KeyframeReason::Explicit
        })
    );

    // 5. Route sampler update propagates to viewer.
    tokio::time::timeout(Duration::from_secs(3), route_rx.wait_for(|v| v.is_some()))
        .await
        .expect("route update timeout")
        .expect("route watch");
    assert_eq!(*route_rx.borrow(), Some((MemberPathKind::Direct, Some(4))));

    // 6. Upward ViewerControl roundtrip (settings, audio toggle, keyframe, input, SendCtrlAltDel).
    let mut updated_settings = StreamSettings::default();
    updated_settings.target_fps = TargetFps::Fps120;
    input
        .update_settings(updated_settings)
        .await
        .expect("update_settings");
    input
        .set_audio_enabled(false)
        .await
        .expect("set_audio_enabled");
    input
        .request_keyframe(1, KeyframeReason::Explicit)
        .await
        .expect("request_keyframe");
    input
        .send(ViewerEvent::SendCtrlAltDel)
        .await
        .expect("send CtrlAltDel");

    let mut received = Vec::new();
    for _ in 0..4 {
        let call = tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
            .await
            .expect("input call timeout")
            .expect("input call");
        received.push(call);
    }
    assert_eq!(
        received,
        vec![
            RecordedInputCall::UpdateSettings(updated_settings),
            RecordedInputCall::SetAudioEnabled(false),
            RecordedInputCall::RequestKeyframe {
                media_epoch: 1,
                reason: KeyframeReason::Explicit,
            },
            RecordedInputCall::Event(ViewerEvent::SendCtrlAltDel),
        ]
    );

    use crate::desktop_stream::{TextCommit, TouchContact, TouchFrame, TouchPhase, TouchTool};
    assert!(input.capabilities.native_touch && input.capabilities.text_commit);
    for event in [
        ViewerEvent::TouchFrame(TouchFrame {
            geometry_generation: 1,
            gesture_id: 1,
            seq: 1,
            sample_us: 25,
            contacts: vec![TouchContact {
                pointer_id: 7,
                phase: TouchPhase::Down,
                tool: TouchTool::Finger,
                x: 123,
                y: 456,
                pressure: None,
            }],
        }),
        ViewerEvent::TextCommit(TextCommit {
            geometry_generation: 1,
            tx: 1,
            text: "输入法".into(),
        }),
        ViewerEvent::wheel_units(-120, 30),
        ViewerEvent::RelativePointer { dx: -65536, dy: 1 },
        ViewerEvent::Button {
            button: MouseButton::X1,
            down: true,
        },
        ViewerEvent::Button {
            button: MouseButton::X1,
            down: false,
        },
        ViewerEvent::ReleaseInput,
    ] {
        input.send(event.clone()).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
                .await
                .unwrap(),
            Some(RecordedInputCall::Event(event))
        );
    }

    // Clean media shutdown releases remote input, not the window suspension.
    let held = HeldControls::default();
    input
        .release_and_finish(&held)
        .await
        .expect("release_and_finish");
    drop(video);
    drop(audio);
    drop(input);
    tokio::time::timeout(Duration::from_secs(2), viewer_task)
        .await
        .expect("viewer_task timed out")
        .expect("viewer_task panicked");
    assert!(leases.is_input_suspended_for(peer_vk.as_bytes()));
    assert!(native.status().suspended_for_stream.contains(&peer_vk));
    drop(window);
    expect_viewer_input_restored(&leases, &native).await;
    assert_eq!(leases.active_user_companion(), Some((5101, 1)));

    ctrl_client.disconnect();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), ctrl_task)
        .await
        .expect("ctrl_task timed out")
        .expect("ctrl_task panicked");
}

#[tokio::test]
async fn abrupt_viewer_pipe_eof_releases_held_input_but_keeps_suspension_across_reconnect() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let config = ServiceConfig::new(Some("MioCubeCrashSvc".to_owned()), Some(data_dir.clone()))
        .expect("service config");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(Arc::clone(&agent_hub), data_dir);
    let (opener, mut harness) = MockViewerOpener::with_session(None);
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases.clone(),
        ServiceLinkLog::Inactive,
        backend as Arc<dyn UserControlBackend>,
        opener.clone(),
    );

    let cancel = CancellationToken::new();
    let peer_vk = SigningKey::generate().verifying_key();
    let (ctrl_io, ctrl_task) = spawn_hub_connection(&hub, 6101, 1, cancel.clone());
    let ctrl = UserControlClient::connect_stream(ctrl_io, 6101, 1)
        .await
        .expect("Conn #1 must be active before opening Conn #2");
    let native = start_viewer_input(&hub, &cancel);
    let window = ctrl
        .acquire_viewer_input(*peer_vk.as_bytes())
        .await
        .unwrap();
    let changes = leases.subscribe();
    let (viewer_io, viewer_task) = spawn_hub_connection(&hub, 6101, 1, cancel.clone());
    let viewer = UserViewerClient::open_stream(
        viewer_io,
        6101,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .expect("open Conn #2");
    assert!(leases.is_input_suspended_for(peer_vk.as_bytes()));

    let (video, mut input, audio, _route_rx) = viewer.into_parts();
    // Press a key (HID usage 0x04 = 'A') and Left mouse button WITHOUT releasing them.
    input
        .send(ViewerEvent::Key {
            usage: 0x04,
            down: true,
        })
        .await
        .expect("send key down");
    input
        .send(ViewerEvent::Button {
            button: MouseButton::Left,
            down: true,
        })
        .await
        .expect("send mouse down");

    // Wait until Session 0 receives both press events into its shadow HeldControls.
    let e1 = tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
        .await
        .expect("press 1 timeout")
        .expect("press 1");
    let e2 = tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
        .await
        .expect("press 2 timeout")
        .expect("press 2");
    assert_eq!(
        e1,
        RecordedInputCall::Event(ViewerEvent::Key {
            usage: 0x04,
            down: true,
        })
    );
    assert_eq!(
        e2,
        RecordedInputCall::Event(ViewerEvent::Button {
            button: MouseButton::Left,
            down: true,
        })
    );

    // Lose only the media transport without Close or ReleaseInput.
    input.abort_transport();
    drop(video);
    drop(audio);
    drop(input);

    // Session 0 must immediately call release_and_finish with both shadow-held releases...
    let release_call = tokio::time::timeout(Duration::from_secs(3), harness.input_rx.recv())
        .await
        .expect("abrupt EOF release timeout")
        .expect("abrupt EOF release call");
    assert_eq!(
        release_call,
        RecordedInputCall::ReleaseAndFinish {
            releases: vec![
                ViewerEvent::Key {
                    usage: 0x04,
                    down: false,
                },
                ViewerEvent::Button {
                    button: MouseButton::Left,
                    down: false,
                },
            ],
        }
    );

    // The old pipe is gone. The window stays open during backoff and redial.
    tokio::time::timeout(Duration::from_secs(3), viewer_task)
        .await
        .expect("viewer_task timed out on abrupt EOF")
        .expect("viewer_task panicked on abrupt EOF");
    assert!(leases.is_input_suspended_for(peer_vk.as_bytes()));
    assert!(native.status().suspended_for_stream.contains(&peer_vk));
    // A failed media open during recovery also leaves the window's lease alone.
    let (failed_io, failed_task) = spawn_hub_connection(&hub, 6101, 1, cancel.clone());
    let failure = UserViewerClient::open_stream(
        failed_io,
        6101,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .err()
    .expect("no replacement session available yet");
    assert_eq!(failure.message, "mock session already consumed");
    failed_task.await.unwrap();
    assert!(native.status().suspended_for_stream.contains(&peer_vk));
    let (session, _retry_harness) = MockViewerOpener::session(None);
    *opener.pending.lock().unwrap() = Some(session);
    let (retry_io, retry_task) = spawn_hub_connection(&hub, 6101, 1, cancel.clone());
    let retry = UserViewerClient::open_stream(
        retry_io,
        6101,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .expect("reconnect Conn #2 under the same viewing lease");
    assert_eq!(leases.total_lease_count(), 2);
    assert!(native.status().suspended_for_stream.contains(&peer_vk));
    let (_video, mut input, _audio, _route) = retry.into_parts();
    input
        .release_and_finish(&HeldControls::default())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), retry_task)
        .await
        .unwrap()
        .unwrap();
    assert!(leases.is_input_suspended_for(peer_vk.as_bytes()));
    assert!(
        !changes.has_changed().unwrap(),
        "media attempts must not churn leases"
    );
    drop(window);
    expect_viewer_input_restored(&leases, &native).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), ctrl_task)
        .await
        .expect("ctrl_task timed out")
        .expect("ctrl_task panicked");
}

#[tokio::test]
async fn viewer_conn2_requires_matching_conn1_and_cancels_when_conn1_closes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let config = ServiceConfig::new(Some("MioCubeBindTest".to_owned()), Some(data_dir.clone()))
        .expect("service config");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(Arc::clone(&agent_hub), data_dir);
    let (opener, mut harness) = MockViewerOpener::with_session(None);
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases.clone(),
        ServiceLinkLog::Inactive,
        backend as Arc<dyn UserControlBackend>,
        opener as Arc<dyn UserViewerSessionOpener>,
    );

    let cancel = CancellationToken::new();
    let peer_vk = SigningKey::generate().verifying_key();

    // 1. Without an active Conn #1, Conn #2 must be rejected before opening any viewer session.
    let (orphan_io, orphan_task) = spawn_hub_connection(&hub, 7101, 1, cancel.clone());
    let orphan_err = UserViewerClient::open_stream(
        orphan_io,
        7101,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .err()
    .expect("orphan Conn #2 without Conn #1 must be rejected");
    assert!(
        orphan_err.message.contains("UserCompanion")
            || orphan_err.message.contains("unauthorized")
            || orphan_err.message.contains("rejected")
            || orphan_err.message.contains("shutdown"),
        "unexpected orphan error: {}",
        orphan_err.message
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), orphan_task).await;

    // 2. Establish Conn #1 for PID 7101 on session 1.
    let (ctrl_io, ctrl_task) = spawn_hub_connection(&hub, 7101, 1, cancel.clone());
    let ctrl = UserControlClient::connect_stream(ctrl_io, 7101, 1)
        .await
        .expect("connect Conn #1");

    // 3. Mismatched PID 7102 on session 1 must be rejected even though Conn #1 is active.
    let (rogue_io, rogue_task) = spawn_hub_connection(&hub, 7102, 1, cancel.clone());
    let rogue_err = UserViewerClient::open_stream(
        rogue_io,
        7102,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .err()
    .expect("mismatched PID Conn #2 must be rejected");
    assert!(!rogue_err.message.is_empty());
    let _ = tokio::time::timeout(Duration::from_secs(2), rogue_task).await;

    // 4. Matching PID 7101 succeeds, holds a key, and is torn down when Conn #1 disconnects!
    let native = start_viewer_input(&hub, &cancel);
    let _window = ctrl
        .acquire_viewer_input(*peer_vk.as_bytes())
        .await
        .unwrap();
    let (viewer_io, viewer_task) = spawn_hub_connection(&hub, 7101, 1, cancel.clone());
    let viewer = UserViewerClient::open_stream(
        viewer_io,
        7101,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .expect("matching Conn #2 must succeed");
    assert!(leases.is_input_suspended_for(peer_vk.as_bytes()));

    let (_video, mut input, _audio, _route_rx) = viewer.into_parts();
    input
        .send(ViewerEvent::Key {
            usage: 0x05,
            down: true,
        })
        .await
        .expect("send key down");
    let _ = tokio::time::timeout(Duration::from_secs(2), harness.input_rx.recv())
        .await
        .expect("press received")
        .expect("press item");

    // Disconnect Conn #1 — child token must cancel Conn #2, release held input, and clear lease!
    ctrl.disconnect();
    tokio::time::timeout(Duration::from_secs(3), ctrl_task)
        .await
        .unwrap()
        .unwrap();
    expect_viewer_input_restored(&leases, &native).await;
    let release_call = tokio::time::timeout(Duration::from_secs(3), harness.input_rx.recv())
        .await
        .expect("Conn #1 close must release Conn #2 held input")
        .expect("release call");
    assert_eq!(
        release_call,
        RecordedInputCall::ReleaseAndFinish {
            releases: vec![ViewerEvent::Key {
                usage: 0x05,
                down: false,
            }],
        }
    );
    let _ = tokio::time::timeout(Duration::from_secs(3), viewer_task).await;
    assert!(!leases.is_input_suspended_for(peer_vk.as_bytes()));
    cancel.cancel();
}

#[tokio::test]
async fn viewer_egress_handles_epoch_reset_route_clear_and_backpressure_keyframe_recovery() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let config = ServiceConfig::new(Some("MioCubeEgressTest".to_owned()), Some(data_dir.clone()))
        .expect("service config");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(Arc::clone(&agent_hub), data_dir);

    let (video_tx, video_rx) = mpsc::channel(64);
    let (audio_tx, audio_rx) = mpsc::channel(32);
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    let route_state = Arc::new(Mutex::new(Some((MemberPathKind::Direct, Some(5)))));
    let route_state_sampler = Arc::clone(&route_state);
    let route_sampler: RouteSampler = Arc::new(move || {
        let current = *route_state_sampler
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Box::pin(async move { current })
    });
    let session = ProxiedViewerSession {
        inputs: crate::desktop_stream::InputCapabilities::WINDOWS,
        video_capture: crate::desktop_stream::VideoCaptureKind::Dxgi,
        audio_capture: crate::desktop_stream::AudioCaptureKind::WindowsLoopback,
        info: UserViewerOpenInfo {
            rotation: crate::desktop_stream::Rotation::R90,
            session_id: 88,
            media_epoch: 1,
            audio_epoch: 1,
            audio_state: AudioHostState::ProcessLoopback,
            host_muted: false,
            codec: Codec::H264,
            supported_codecs: Vec::new(),
            encoder_name: Some("mediacodec-h264".into()),
            frame_size: (1920, 1080),
            displays: DisplayTopology::default(),
            initial_route: Some((MemberPathKind::Direct, Some(5))),
        },
        video: Box::new(MockProxiedVideo { rx: video_rx }),
        audio: Box::new(MockProxiedAudio { rx: audio_rx }),
        input: Box::new(MockProxiedInput { tx: input_tx }),
        route_sampler: Some(route_sampler),
    };
    let opener = Arc::new(MockViewerOpener {
        pending: Mutex::new(Some(session)),
    });
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases,
        ServiceLinkLog::Inactive,
        backend as Arc<dyn UserControlBackend>,
        opener as Arc<dyn UserViewerSessionOpener>,
    );

    let cancel = CancellationToken::new();
    let peer_vk = SigningKey::generate().verifying_key();
    let (ctrl_io, ctrl_task) = spawn_hub_connection(&hub, 7201, 1, cancel.clone());
    let _ctrl = UserControlClient::connect_stream(ctrl_io, 7201, 1)
        .await
        .expect("Conn #1");

    let (viewer_io, viewer_task) = spawn_hub_connection(&hub, 7201, 1, cancel.clone());
    let viewer = UserViewerClient::open_stream(
        viewer_io,
        7201,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .expect("Conn #2");
    assert_eq!(
        viewer.info().encoder_name.as_deref(),
        Some("mediacodec-h264")
    );
    assert_eq!(
        viewer.info().initial_route,
        Some((MemberPathKind::Direct, Some(5)))
    );
    let (mut video, mut input, mut audio, mut route_rx) = viewer.into_parts();

    // 1. Route transitions from Some(Direct, 5) to None (disconnected) must be delivered!
    assert_eq!(*route_rx.borrow(), Some((MemberPathKind::Direct, Some(5))));
    *route_state.lock().unwrap_or_else(|e| e.into_inner()) = None;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            route_rx.changed().await.expect("route watch open");
            if route_rx.borrow().is_none() {
                break;
            }
        }
    })
    .await
    .expect("route clearing Some -> None must propagate");

    // 2. Flood epoch 1 frames followed by EpochReset(2) + epoch 2 keyframe
    //    and reliable CtrlAltDelResult control message.
    for seq in 1u64..=12 {
        let _ = video_tx
            .send(Ok(ViewerMediaEvent::Frame {
                media_epoch: 1,
                frame: Frame {
                    sequence: seq,
                    capture_us: seq * 16_000,
                    random_access: seq == 1,
                    data: vec![0xAA; 16 * 1024],
                },
            }))
            .await;
    }
    let _ = audio_tx
        .send(Ok(ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: AudioFrame::opus(1, 20_000, vec![1, 2, 3, 4]),
        }))
        .await;
    let _ = video_tx
        .send(Ok(ViewerMediaEvent::EpochReset {
            media_epoch: 2,
            rotation: crate::desktop_stream::Rotation::R180,
            reason: None,
            codec: Codec::H264,
            encoder_name: None,
            width: 1280,
            height: 720,
        }))
        .await;
    let _ = video_tx
        .send(Ok(ViewerMediaEvent::CtrlAltDelResult {
            outcome: CtrlAltDelOutcome::Sent,
            detail: Some("sas-ok".to_owned()),
        }))
        .await;
    let _ = video_tx
        .send(Ok(ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame {
                sequence: 1,
                capture_us: 100_000,
                random_access: true,
                data: vec![0xBB; 4096],
            },
        }))
        .await;

    let mut saw_epoch_reset = false;
    let mut saw_cad_result = false;
    let mut saw_epoch2_keyframe = false;
    tokio::time::timeout(Duration::from_secs(4), async {
        while !(saw_epoch_reset && saw_cad_result && saw_epoch2_keyframe) {
            match video.next_event().await.expect("viewer media event") {
                ViewerMediaEvent::EpochReset {
                    media_epoch: 2,
                    rotation: crate::desktop_stream::Rotation::R180,
                    encoder_name: None,
                    width: 1280,
                    height: 720,
                    ..
                } => saw_epoch_reset = true,
                ViewerMediaEvent::CtrlAltDelResult {
                    outcome: CtrlAltDelOutcome::Sent,
                    detail,
                } if detail.as_deref() == Some("sas-ok") => saw_cad_result = true,
                ViewerMediaEvent::Frame {
                    media_epoch: 2,
                    frame,
                } if frame.random_access && frame.data.len() == 4096 => {
                    saw_epoch2_keyframe = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("must receive EpochReset, CtrlAltDelResult, and epoch 2 keyframe");

    // The video reset did not evict queued epoch-1 audio.
    let old_audio = tokio::time::timeout(Duration::from_secs(3), audio.next_event())
        .await
        .expect("audio must survive the video reset")
        .expect("audio frame");
    assert!(matches!(
        old_audio,
        ViewerAudioEvent::Frame { audio_epoch: 1, frame } if frame.payload == vec![1, 2, 3, 4]
    ));

    audio_tx
        .send(Ok(ViewerAudioEvent::EpochReset {
            audio_epoch: 2,
            reason: None,
        }))
        .await
        .unwrap();
    audio_tx
        .send(Ok(ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: AudioFrame::opus(99, 40_000, vec![0xAA]),
        }))
        .await
        .unwrap();
    let _ = audio_tx
        .send(Ok(ViewerAudioEvent::Frame {
            audio_epoch: 2,
            frame: AudioFrame::opus(2, 100_000, vec![9, 8, 7, 6]),
        }))
        .await;

    let reset = tokio::time::timeout(Duration::from_secs(3), audio.next_event())
        .await
        .expect("audio epoch reset")
        .expect("audio event");
    assert!(matches!(
        reset,
        ViewerAudioEvent::EpochReset { audio_epoch: 2, .. }
    ));
    let fresh_audio = tokio::time::timeout(Duration::from_secs(3), audio.next_event())
        .await
        .expect("new-epoch audio after the reset")
        .expect("audio frame");
    assert!(matches!(
        fresh_audio,
        ViewerAudioEvent::Frame { audio_epoch: 2, frame } if frame.payload == vec![9, 8, 7, 6]
    ));

    // The same viewer's video stays in epoch 2 after the independent audio reset.
    video_tx
        .send(Ok(ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame {
                sequence: 2,
                capture_us: 116_000,
                random_access: false,
                data: vec![0xCC],
            },
        }))
        .await
        .unwrap();
    let next_video = tokio::time::timeout(Duration::from_secs(3), video.next_event())
        .await
        .expect("video must survive the audio reset")
        .expect("video frame");
    assert!(matches!(
        next_video,
        ViewerMediaEvent::Frame { media_epoch: 2, frame } if frame.sequence == 2
    ));

    let empty_held = crate::desktop_stream::HeldControls::default();
    let _ = input.release_and_finish(&empty_held).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(call) = input_rx.recv().await {
            if matches!(call, RecordedInputCall::ReleaseAndFinish { .. }) {
                break;
            }
        }
    })
    .await;
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), viewer_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ctrl_task).await;
}

#[tokio::test]
async fn viewer_track_controls_survive_inbox_pressure_and_close_waits_for_receipt() {
    use crate::windows_service::{
        ipc::{
            ControlMessage, FrameReader, IPC_VERSION, PipeRole, WRITE_TIMEOUT,
            write_control_with_timeout, write_json_frame_with_timeout,
        },
        user_protocol::{UserViewerClientMessage, UserViewerServerMessage},
    };
    use tokio::sync::oneshot;

    let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
    let (close_seen_tx, close_seen_rx) = oneshot::channel();
    let (send_receipt, receipt_allowed) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut reader = FrameReader::new();
        assert!(matches!(
            reader.read_control(&mut server_io).await.unwrap(),
            ControlMessage::Hello {
                role: PipeRole::UserViewer,
                ..
            }
        ));
        write_control_with_timeout(
            &mut server_io,
            &ControlMessage::Welcome {
                service_name: "MioCubeViewerReceiptTest".into(),
                service_pid: std::process::id(),
                active_console_session: Some(1),
                protocol_version: IPC_VERSION,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        let open = reader.read_raw_frame(&mut server_io).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<UserViewerClientMessage>(&open.1).unwrap(),
            UserViewerClientMessage::Open { .. }
        ));
        let opened = UserViewerServerMessage::Opened {
            info: Box::new(UserViewerOpenInfo {
                rotation: crate::desktop_stream::Rotation::R90,
                session_id: 44,
                media_epoch: 1,
                audio_epoch: 1,
                audio_state: AudioHostState::ProcessLoopback,
                host_muted: false,
                codec: Codec::H264,
                supported_codecs: Vec::new(),
                encoder_name: Some("mediacodec-h264".into()),
                frame_size: (1920, 1080),
                displays: DisplayTopology::default(),
                initial_route: None,
            }),
        };
        let opened = super::user_protocol::ViewerOpened {
            version: crate::desktop_stream::PROTOCOL_VERSION,
            inputs: crate::desktop_stream::InputCapabilities::WINDOWS,
            video_capture: crate::desktop_stream::VideoCaptureKind::Dxgi,
            audio_capture: crate::desktop_stream::AudioCaptureKind::WindowsLoopback,
            response: opened,
        };
        write_json_frame_with_timeout(&mut server_io, &opened, WRITE_TIMEOUT)
            .await
            .unwrap();
        // The application is deliberately not consuming either track yet.
        for _ in 0..300 {
            for notice in [
                UserViewerServerMessage::CtrlAltDelResult {
                    outcome: CtrlAltDelOutcome::Sent,
                    detail: None,
                },
                UserViewerServerMessage::AudioStateChanged {
                    state: AudioHostState::ProcessLoopback,
                    host_muted: true,
                },
            ] {
                write_json_frame_with_timeout(&mut server_io, &notice, WRITE_TIMEOUT)
                    .await
                    .unwrap();
            }
        }
        for notice in [
            UserViewerServerMessage::EpochReset {
                media_epoch: 3,
                rotation: crate::desktop_stream::Rotation::R180,
                reason: None,
                codec: Codec::H264,
                encoder_name: None,
                width: 1280,
                height: 720,
            },
            UserViewerServerMessage::AudioEpochReset {
                audio_epoch: 2,
                reason: None,
            },
            UserViewerServerMessage::AudioEpochReset {
                audio_epoch: 1,
                reason: None,
            },
            UserViewerServerMessage::AudioStateChanged {
                state: AudioHostState::Unavailable,
                host_muted: false,
            },
            UserViewerServerMessage::RouteUpdated {
                kind: Some(MemberPathKind::Direct),
                rtt_ms: None,
            },
        ] {
            write_json_frame_with_timeout(&mut server_io, &notice, WRITE_TIMEOUT)
                .await
                .unwrap();
        }
        let release = reader.read_raw_frame(&mut server_io).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<UserViewerClientMessage>(&release.1).unwrap(),
            UserViewerClientMessage::Input {
                event: ViewerEvent::ReleaseInput
            }
        ));
        let close = reader.read_raw_frame(&mut server_io).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<UserViewerClientMessage>(&close.1).unwrap(),
            UserViewerClientMessage::Close
        ));
        close_seen_tx.send(()).unwrap();
        receipt_allowed.await.unwrap();
        write_json_frame_with_timeout(
            &mut server_io,
            &UserViewerServerMessage::Closed {
                issue: None,
                reason: None,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
    });

    let viewer = UserViewerClient::open_stream(
        client_io,
        7104,
        1,
        SigningKey::generate().verifying_key().to_string(),
        StreamSettings::default(),
    )
    .await
    .unwrap();
    let (mut video, mut input, mut audio, mut route) = viewer.into_parts();
    tokio::time::timeout(Duration::from_secs(2), async {
        // The route update is after the flood and both reset barriers on the wire.
        route.changed().await.unwrap();
        assert!(matches!(
            video.next_event().await.unwrap(),
            ViewerMediaEvent::EpochReset { media_epoch: 3, .. }
        ));
        assert!(matches!(
            audio.next_event().await.unwrap(),
            ViewerAudioEvent::EpochReset { audio_epoch: 2, .. }
        ));
        assert!(matches!(
            audio.next_event().await.unwrap(),
            ViewerAudioEvent::StateChanged {
                state: AudioHostState::Unavailable,
                host_muted: false
            }
        ));
    })
    .await
    .unwrap();

    let held = HeldControls::default();
    let finish = input.release_and_finish(&held);
    tokio::pin!(finish);
    tokio::select! {
        biased;
        result = &mut finish => panic!("close finished without its receipt: {result:?}"),
        seen = close_seen_rx => seen.unwrap(),
    }
    send_receipt.send(()).unwrap();
    finish.await.unwrap();
    assert_eq!(
        video.next_event().await.unwrap_err().kind(),
        io::ErrorKind::ConnectionReset
    );
    server.await.unwrap();
}

#[tokio::test]
async fn viewer_closed_with_denied_issue_surfaces_non_interrupted_on_video_and_input_race() {
    use crate::{
        desktop_stream::{interrupted, stream_issue_from_error},
        desktop_stream_wire::StreamIssue,
        windows_service::{
            ipc::{
                ControlMessage, FrameReader, IPC_VERSION, PipeRole, WRITE_TIMEOUT,
                write_control_with_timeout, write_json_frame_with_timeout,
            },
            user_protocol::{UserViewerClientMessage, UserViewerServerMessage},
        },
    };

    let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
    let server = tokio::spawn(async move {
        let mut reader = FrameReader::new();
        assert!(matches!(
            reader.read_control(&mut server_io).await.unwrap(),
            ControlMessage::Hello {
                role: PipeRole::UserViewer,
                ..
            }
        ));
        write_control_with_timeout(
            &mut server_io,
            &ControlMessage::Welcome {
                service_name: "MioCubeViewerDeniedCloseTest".into(),
                service_pid: std::process::id(),
                active_console_session: Some(1),
                protocol_version: IPC_VERSION,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        let open = reader.read_raw_frame(&mut server_io).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<UserViewerClientMessage>(&open.1).unwrap(),
            UserViewerClientMessage::Open { .. }
        ));
        let opened = super::user_protocol::ViewerOpened {
            version: crate::desktop_stream::PROTOCOL_VERSION,
            inputs: crate::desktop_stream::InputCapabilities::WINDOWS,
            video_capture: crate::desktop_stream::VideoCaptureKind::Dxgi,
            audio_capture: crate::desktop_stream::AudioCaptureKind::WindowsLoopback,
            response: UserViewerServerMessage::Opened {
                info: Box::new(UserViewerOpenInfo {
                    rotation: crate::desktop_stream::Rotation::R0,
                    session_id: 45,
                    media_epoch: 1,
                    audio_epoch: 1,
                    audio_state: AudioHostState::Unavailable,
                    host_muted: false,
                    codec: Codec::H264,
                    supported_codecs: Vec::new(),
                    encoder_name: None,
                    frame_size: (1920, 1080),
                    displays: DisplayTopology::default(),
                    initial_route: None,
                }),
            },
        };
        write_json_frame_with_timeout(&mut server_io, &opened, WRITE_TIMEOUT)
            .await
            .unwrap();
        write_json_frame_with_timeout(
            &mut server_io,
            &UserViewerServerMessage::Closed {
                issue: Some(StreamIssue::Denied),
                reason: Some("desktop sharing is not available to this viewer".into()),
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
    });

    let viewer = UserViewerClient::open_stream(
        client_io,
        7105,
        1,
        SigningKey::generate().verifying_key().to_string(),
        StreamSettings::default(),
    )
    .await
    .unwrap();
    let (mut video, mut input, _audio, _route) = viewer.into_parts();

    // Exercise the exit race where `ProxyViewerInput::send()` observes channel
    // closure BEFORE `ProxyViewerVideo::next_event()` is polled.
    let input_err = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match input.send(ViewerEvent::KeepAlive).await {
                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(err) => break err,
            }
        }
    })
    .await
    .expect("input channel must surface Denied close");
    assert!(
        !interrupted(&input_err),
        "Denied close must not look interrupted on input race: {input_err}"
    );
    assert_eq!(
        stream_issue_from_error(&ClientError::from(input_err)),
        StreamIssue::Denied
    );

    let video_err = tokio::time::timeout(Duration::from_secs(2), video.next_event())
        .await
        .expect("video must surface Denied close")
        .unwrap_err();
    assert!(
        !interrupted(&video_err),
        "Denied close must not look interrupted on video: {video_err}"
    );
    assert_eq!(
        stream_issue_from_error(&ClientError::from(video_err)),
        StreamIssue::Denied
    );

    server.await.unwrap();
}

#[tokio::test]
async fn conn2_service_forwards_denied_issue_across_proxy_to_video_and_input() {
    use crate::{
        desktop_stream::{interrupted, issue_to_io, stream_issue_from_error},
        desktop_stream_wire::StreamIssue,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let config = ServiceConfig::new(Some("MioCubeViewerDeniedSvc".to_owned()), Some(data_dir.clone()))
        .expect("service config");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let backend = MockControlBackend::new(Arc::clone(&agent_hub), data_dir);
    let (opener, harness) = MockViewerOpener::with_session(None);
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases,
        ServiceLinkLog::Inactive,
        backend as Arc<dyn UserControlBackend>,
        opener as Arc<dyn UserViewerSessionOpener>,
    );

    let cancel = CancellationToken::new();
    let (ctrl_io, ctrl_task) = spawn_hub_connection(&hub, 5190, 1, cancel.clone());
    let _ctrl_client = UserControlClient::connect_stream(ctrl_io, 5190, 1)
        .await
        .expect("Conn #1 connect");

    let peer_vk = SigningKey::generate().verifying_key();
    let (viewer_io, viewer_task) = spawn_hub_connection(&hub, 5190, 1, cancel.clone());
    let viewer = UserViewerClient::open_stream(
        viewer_io,
        5190,
        1,
        peer_vk.to_string(),
        StreamSettings::default(),
    )
    .await
    .expect("Conn #2 open_stream");
    let (mut video, mut input, _audio, _route) = viewer.into_parts();

    harness
        .video_tx
        .send(Err(issue_to_io(
            StreamIssue::Denied,
            "desktop sharing is not available to this viewer".into(),
        )))
        .await
        .expect("send remote Denied error");

    let video_err = tokio::time::timeout(Duration::from_secs(2), video.next_event())
        .await
        .expect("video Denied timeout")
        .unwrap_err();
    assert!(!interrupted(&video_err), "{video_err}");
    assert_eq!(
        stream_issue_from_error(&ClientError::from(video_err)),
        StreamIssue::Denied
    );

    let input_err = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match input.send(ViewerEvent::KeepAlive).await {
                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(err) => break err,
            }
        }
    })
    .await
    .expect("input Denied timeout");
    assert!(!interrupted(&input_err), "{input_err}");
    assert_eq!(
        stream_issue_from_error(&ClientError::from(input_err)),
        StreamIssue::Denied
    );

    let _ = tokio::time::timeout(Duration::from_secs(2), viewer_task).await;
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), ctrl_task).await;
}

#[tokio::test]
async fn conn1_cancelled_calls_restore_capacity_while_the_host_is_still_busy() {
    struct BlockingControlBackend {
        started: Arc<tokio::sync::Notify>,
        release_gate: Arc<tokio::sync::Notify>,
        force_release_count: AtomicUsize,
    }

    impl UserControlBackend for BlockingControlBackend {
        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            _runtime: ServiceRuntimeSnapshot,
            _event_tx: mpsc::Sender<UserControlServerMessage>,
            conn_cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            Box::pin(async move {
                match request {
                    UserControlRequest::PingMember { .. } => {
                        self.started.notify_one();
                        tokio::select! {
                            _ = self.release_gate.notified() => UserControlResponse::Ok,
                            _ = conn_cancel.cancelled() => UserControlResponse::Error {
                                message: "cancelled".to_owned(),
                            },
                        }
                    }
                    UserControlRequest::ForceReleaseDesktopInput => {
                        self.force_release_desktop_input();
                        UserControlResponse::Ok
                    }
                    _ => UserControlResponse::Ok,
                }
            })
        }

        fn force_release_desktop_input(&self) {
            self.force_release_count.fetch_add(1, Ordering::AcqRel);
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let config = ServiceConfig::new(
        Some("MioCubePendingTest".to_owned()),
        Some(temp.path().to_path_buf()),
    )
    .expect("service config");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let release_gate = Arc::new(tokio::sync::Notify::new());
    let backend = Arc::new(BlockingControlBackend {
        started: Arc::clone(&started),
        release_gate: Arc::clone(&release_gate),
        force_release_count: AtomicUsize::new(0),
    });
    let (opener, _harness) = MockViewerOpener::with_session(None);
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases,
        ServiceLinkLog::Inactive,
        Arc::clone(&backend) as Arc<dyn UserControlBackend>,
        opener as Arc<dyn UserViewerSessionOpener>,
    );

    let cancel = CancellationToken::new();
    let (client_io, server_task) = spawn_hub_connection(&hub, 7301, 1, cancel.clone());
    let client = UserControlClient::connect_stream(client_io, 7301, 1)
        .await
        .expect("connect Conn #1");

    // Drop each normal call only after dispatch. None of the host tasks can
    // finish, but the client must admit another ordinary call after a full batch.
    for _ in 0..super::user_protocol::MAX_PENDING_USER_RPCS {
        tokio::select! {
            result = client.call(UserControlRequest::PingMember {
                peer: "peer-block".to_owned(),
            }) => panic!("blocked request finished early: {result:?}"),
            _ = started.notified() => {}
        }
    }
    client.force_release_desktop_input().await.unwrap();
    assert_eq!(backend.force_release_count.load(Ordering::Acquire), 1);
    assert!(matches!(
        client
            .call(UserControlRequest::GetDiagnosticsSnapshot)
            .await
            .unwrap(),
        UserControlResponse::DiagnosticsSnapshot { .. }
    ));

    release_gate.notify_waiters();
    client.disconnect();
    cancel.cancel();
    server_task.await.unwrap();
}

// Relay one frame at a time so either direction can stall independently
// without replacing the Conn #1 handshake, writer or pending-request map.
async fn relay_control_frame(
    from: &mut tokio::io::DuplexStream,
    to: &mut tokio::io::DuplexStream,
) -> Vec<u8> {
    use super::ipc::{FrameKind, read_raw_frame, write_raw_frame};

    let (kind, bytes) = read_raw_frame(from).await.unwrap();
    assert_eq!(kind, FrameKind::ControlJson);
    write_raw_frame(to, kind, &bytes).await.unwrap();
    bytes
}

async fn control_test_wire(
    capacity: usize,
    host: &mut tokio::io::DuplexStream,
) -> (UserControlClient, tokio::io::DuplexStream) {
    let (io, mut wire) = tokio::io::duplex(capacity);
    let (client, ()) = tokio::join!(UserControlClient::connect_stream(io, 7302, 1), async {
        relay_control_frame(&mut wire, host).await;
        relay_control_frame(host, &mut wire).await;
    });
    (client.unwrap(), wire)
}

#[tokio::test]
async fn conn1_archive_backpressure_delivers_the_urgent_ack_or_disconnects_before_drain() {
    use super::{
        ipc::FRAME_HEADER_BYTES, user_bridge::CONTROL_URGENT_CAPACITY,
        user_protocol::UserControlEnvelope,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const BODY: usize = 64 * 1024;
    #[derive(Default)]
    struct ArchiveBackend {
        released: tokio::sync::Notify,
        ping_started: tokio::sync::Notify,
        drain: tokio::sync::Notify,
    }

    impl UserControlBackend for ArchiveBackend {
        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            _runtime: ServiceRuntimeSnapshot,
            _event_tx: mpsc::Sender<UserControlServerMessage>,
            _conn_cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            Box::pin(async move {
                match request {
                    UserControlRequest::PrepareEncryptedBackup { .. } => {
                        UserControlResponse::EncryptedBackup {
                            envelope: "x".repeat(BODY).into(),
                        }
                    }
                    UserControlRequest::PingMember { .. } => {
                        // Model an unrelated RPC that outlives connection cancellation.
                        self.ping_started.notify_one();
                        self.drain.notified().await;
                        UserControlResponse::Ok
                    }
                    _ => panic!("unexpected backend request"),
                }
            })
        }

        fn force_release_desktop_input(&self) {
            self.released.notify_one();
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let backend = Arc::new(ArchiveBackend::default());
    let hub = UserBridgeHub::new(
        ServiceConfig::new(Some("MioCubeUrgentTest".into()), Some(temp.path().into())).unwrap(),
        new_test_agent_hub(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        backend.clone(),
        Arc::new(MockViewerOpener {
            pending: Mutex::new(None),
        }),
    );

    for queued in [0, CONTROL_URGENT_CAPACITY] {
        let (mut host, server) = tokio::io::duplex(4096);
        let service = hub.clone();
        let task = tokio::spawn(async move {
            service
                .serve_connection(
                    server,
                    ValidatedPipeClient {
                        pid: 7302,
                        session_id: 1,
                    },
                    CancellationToken::new(),
                    CancellationToken::new(),
                    || Some(1),
                )
                .await
        });
        let (client, mut wire) = control_test_wire(4096, &mut host).await;
        let backup = client.call(UserControlRequest::PrepareEncryptedBackup {
            passphrase: "test archive passphrase".to_owned().into(),
        });
        tokio::pin!(backup);
        tokio::select! {
            result = &mut backup => panic!("missing archive: {result:?}"),
            () = async {
                relay_control_frame(&mut wire, &mut host).await;
                let header = relay_control_frame(&mut host, &mut wire).await;
                assert!(matches!(
                    serde_json::from_slice::<UserControlServerMessage>(&header).unwrap(),
                    UserControlServerMessage::Response {
                        result: UserControlResponse::ArchiveReady { length }, ..
                    } if length == BODY as u64
                ));
            } => {}
        }

        // Stop reading mid-chunk. The writer cannot drain even one urgent
        // reply until the rest of the 64 KiB body fits through the 4 KiB pipe.
        let mut prefix = [0; FRAME_HEADER_BYTES + 1];
        host.read_exact(&mut prefix).await.unwrap();
        wire.write_all(&prefix).await.unwrap();
        tokio::select! {
            result = client.call(UserControlRequest::PingMember { peer: "held".into() }) =>
                panic!("unexpected ping result: {result:?}"),
            () = async {
                relay_control_frame(&mut wire, &mut host).await;
                backend.ping_started.notified().await;
            } => {}
        }

        let ack = tokio::time::timeout(Duration::from_secs(1), async {
            for _ in 0..queued {
                assert!(client.try_force_release_desktop_input());
                relay_control_frame(&mut wire, &mut host).await;
                backend.released.notified().await;
            }
            let (ack, ()) = tokio::join!(client.force_release_desktop_input(), async {
                let bytes = relay_control_frame(&mut wire, &mut host).await;
                let urgent: UserControlEnvelope = serde_json::from_slice(&bytes).unwrap();
                assert!(matches!(
                    urgent.request,
                    UserControlRequest::ForceReleaseDesktopInput
                ));
                backend.released.notified().await;
                if queued == 0 {
                    let mut body = vec![0; BODY];
                    host.read_exact(&mut body).await.unwrap();
                    wire.write_all(&body).await.unwrap();
                    let reply = relay_control_frame(&mut host, &mut wire).await;
                    assert!(matches!(
                        serde_json::from_slice::<UserControlServerMessage>(&reply).unwrap(),
                        UserControlServerMessage::Response {
                            request_id, result: UserControlResponse::Ok
                        } if request_id == urgent.request_id
                    ));
                    // Withhold only the empty commit frame after all data and the Ok.
                } else {
                    // Only a real host EOF can end this copy. No synthetic close
                    // or RPC cleanup may be required to unblock the caller.
                    assert!(tokio::io::copy(&mut host, &mut wire).await.unwrap() < BODY as u64);
                }
                drop(wire);
            });
            ack
        })
        .await
        .expect("release must execute and resolve before the 2 s caller deadline");
        if queued == 0 {
            ack.unwrap();
        } else {
            assert!(matches!(
                ack,
                Err(ControlAckError::Ipc(IpcError::Io(err)))
                    if err.kind() == io::ErrorKind::UnexpectedEof
                        && err.to_string().contains("outcome unknown")
            ));
            assert!(client.is_closed());
        }
        assert!(matches!(backup.await, Err(IpcError::Io(_))));
        backend.drain.notify_one();
        drop(host);
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn conn1_urgent_deadline_and_late_replies_across_operator_changes_and_reconnect() {
    use super::{
        ipc::{read_raw_frame, write_raw_frame},
        user_bridge::CONTROL_URGENT_CAPACITY,
        user_protocol::UserControlEnvelope,
    };

    let temp = tempfile::tempdir().unwrap();
    let agent = new_test_agent_hub();
    let backend = MockControlBackend::new(agent.clone(), temp.path().into());
    let hub = UserBridgeHub::new(
        ServiceConfig::new(Some("MioCubeUrgentTest".into()), Some(temp.path().into())).unwrap(),
        agent,
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        backend.clone(),
        Arc::new(MockViewerOpener {
            pending: Mutex::new(None),
        }),
    );
    let policy = temp.path().join("localapi-operator.json");
    let grant = serde_json::to_vec(OPERATOR_SID).unwrap();
    std::fs::write(&policy, &grant).unwrap();
    let connect = || {
        spawn_hub_connection_with_identity(
            &hub,
            7302,
            1,
            CancellationToken::new(),
            console_companion,
        )
    };

    // Smaller than one envelope: once the peer stops reading, one request
    // occupies the writer and the next 16 fill the urgent FIFO.
    let (mut host, task) = connect();
    let (client, mut wire) = control_test_wire(16, &mut host).await;
    let first = client.force_release_desktop_input();
    tokio::pin!(first);
    let old = tokio::select! {
        result = &mut first => panic!("missing reply: {result:?}"),
        bytes = relay_control_frame(&mut wire, &mut host) => {
            serde_json::from_slice::<UserControlEnvelope>(&bytes).unwrap()
        }
    };
    let (kind, late_ok) = read_raw_frame(&mut host).await.unwrap();
    assert!(matches!(
        old.request,
        UserControlRequest::ForceReleaseDesktopInput
    ));
    assert!(matches!(
        serde_json::from_slice::<UserControlServerMessage>(&late_ok).unwrap(),
        UserControlServerMessage::Response {
            request_id, result: UserControlResponse::Ok
        } if request_id == old.request_id
    ));
    for _ in 0..CONTROL_URGENT_CAPACITY {
        assert!(client.try_force_release_desktop_input());
    }
    tokio::time::timeout(Duration::from_secs(1), async {
        while !client.try_force_release_desktop_input() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writer must take one envelope");
    assert!(!client.try_force_release_desktop_input());

    let started = tokio::time::Instant::now();
    let blocked = tokio::time::timeout(
        Duration::from_millis(2500),
        client.force_release_desktop_input(),
    )
    .await
    .expect("the urgent deadline must expire before the pipe write timeout");
    assert!(started.elapsed() >= Duration::from_secs(2));
    for result in [blocked, first.await] {
        assert!(matches!(
            result,
            Err(ControlAckError::Ipc(IpcError::Timeout(_)))
        ));
    }

    for _ in 0..=CONTROL_URGENT_CAPACITY {
        read_raw_frame(&mut wire).await.unwrap();
    }
    std::fs::write(&policy, b"null").unwrap();
    let (denied, refusal) = tokio::join!(client.force_release_desktop_input(), async {
        let bytes = relay_control_frame(&mut wire, &mut host).await;
        let next: UserControlEnvelope = serde_json::from_slice(&bytes).unwrap();
        assert_ne!(next.request_id, old.request_id);
        write_raw_frame(&mut wire, kind, &late_ok).await.unwrap();
        relay_control_frame(&mut host, &mut wire).await
    });
    assert!(matches!(
        denied,
        Err(ControlAckError::Rejected { code, .. }) if code == "permission_denied"
    ));
    assert_eq!(backend.force_release_count.load(Ordering::Acquire), 1);
    client.disconnect();
    drop(host);
    task.await.unwrap();

    std::fs::write(&policy, &grant).unwrap();
    let (mut host, task) = connect();
    let (client, mut wire) = control_test_wire(4096, &mut host).await;
    let (fresh, ()) = tokio::join!(client.force_release_desktop_input(), async {
        let bytes = relay_control_frame(&mut wire, &mut host).await;
        let next: UserControlEnvelope = serde_json::from_slice(&bytes).unwrap();
        assert_ne!(next.request_id, old.request_id);
        // Replay the old refusal first: only this connection's Ok can succeed.
        write_raw_frame(&mut wire, kind, &refusal).await.unwrap();
        relay_control_frame(&mut host, &mut wire).await;
    });
    fresh.unwrap();
    assert_eq!(backend.force_release_count.load(Ordering::Acquire), 2);
    client.disconnect();
    drop(host);
    task.await.unwrap();
}

#[tokio::test]
async fn service_node_host_rejects_user_file_io_and_companion_writes_recovery_card_locally() {
    use super::collab_files::ERR_NO_INTERACTIVE_COMPANION;
    use super::user_bridge::{ServiceNodeHost, write_recovery_card_file};
    use super::user_protocol::FileReceiveFolderDto;

    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("service-data");
    let agent_hub = new_test_agent_hub();
    let leases = LeaseRegistry::new();
    let shutdown = CancellationToken::new();
    let host = ServiceNodeHost::new(data_dir, agent_hub, leases, shutdown);
    let runtime = ServiceRuntimeSnapshot {
        run_id: None,
        service_name: "MioCubeFileIoTest".to_owned(),
        service_pid: 4242,
        link_log: Default::default(),
        agent_connected: false,
        agent_session_id: None,
        host_mute_enabled: false,
        features: None,
        caller_access_tier: None,
    };
    let (event_tx, _event_rx) = mpsc::channel(8);
    let conn_cancel = CancellationToken::new();

    for req in [
        UserControlRequest::SetFileReceiveFolder {
            folder: FileReceiveFolderDto::ChosenDirectory {
                path: temp.path().join("user-recv"),
            },
        },
        UserControlRequest::SubmitFileShare {
            peer: "peer-1".to_owned(),
            paths: vec![temp.path().join("secret.txt")],
        },
        UserControlRequest::SavedFilePath {
            task: "tx-1".to_owned(),
        },
        UserControlRequest::ContinueFile {
            task: "tx-1".to_owned(),
            path: Some(temp.path().join("user-recv")),
        },
        UserControlRequest::CancelFile {
            task: "tx-1".into(),
        },
        UserControlRequest::ClearFilePartial {
            task: "tx-1".into(),
        },
        UserControlRequest::DecideFile {
            task: "tx-1".into(),
            approve: true,
        },
    ] {
        let resp = host
            .handle_request(req, runtime.clone(), event_tx.clone(), conn_cancel.clone())
            .await;
        assert!(
            matches!(resp, UserControlResponse::CodedError { ref code, .. }
            if code == ERR_NO_INTERACTIVE_COMPANION),
            "{resp:?}"
        );
    }

    // Companion-side recovery card helper writes locally at Medium IL without LocalSystem I/O.
    let card_path = temp.path().join("nested").join("recovery-card.txt");
    write_recovery_card_file(&card_path, "MIOCUBE-RECOVERY-TEST-CARD")
        .expect("companion local recovery card write");
    let content = std::fs::read_to_string(&card_path).expect("read written card");
    assert_eq!(content, "MIOCUBE-RECOVERY-TEST-CARD");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_quit_suspends_only_desktop_hosts_until_a_new_companion_attaches()
-> Result<(), crate::native_client::ClientError> {
    use crate::{
        desktop_input::{Point, Rect},
        desktop_stream::{DesktopStreamHost, HostSession},
        forwarding::{Protocol, ServeRule},
        manual_admission::AdmissionStage,
        native_client::NativeClient,
        resources::ResourceConfig,
        service_policy::{ServiceRule, now},
        virtual_network::tun::{InMemoryTun, TunConfig},
        windows_service::ipc::{
            ControlMessage, FrameReader, IpcFrame, WRITE_TIMEOUT, write_control_with_timeout,
        },
    };
    use miocube_types::host_ipc::ForwardProtocol;
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const AGENT_WAIT: Duration = Duration::from_secs(5);
    const FORWARD_WAIT: Duration = Duration::from_secs(15);

    async fn expect_capture(agent_io: &mut tokio::io::DuplexStream, expected: bool) {
        let mut reader = FrameReader::new();
        tokio::time::timeout(AGENT_WAIT, async {
            loop {
                if matches!(
                    reader.read_frame(agent_io).await.unwrap(),
                    IpcFrame::Control(ControlMessage::DesktopInputCapture { enabled }) if enabled == expected
                ) {
                    break;
                }
            }
        })
        .await
        .expect("desktop agent did not receive the capture transition");
    }

    struct StreamHost;
    impl DesktopStreamHost for StreamHost {
        fn serve(
            &self,
            session: HostSession,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
            Box::pin(async move {
                let (frames, source) = mpsc::channel(1);
                frames
                    .send(Ok(Frame {
                        sequence: 1,
                        capture_us: 32000,
                        random_access: true,
                        data: vec![0x0a, 1, 4, 0x32, 1, 0x10],
                    }))
                    .await
                    .map_err(io::Error::other)?;
                session.serve_frames(source, |_| Ok(())).await
            })
        }
    }

    let root = tempfile::tempdir()?;
    let base = root.path().join("service");
    let resources = ResourceConfig {
        replacement: Some(Vec::new()),
        ..Default::default()
    };
    let client = Arc::new(
        NativeClient::create_with_resources(
            base.join("node"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await?,
    );
    client.export_recovery_card(Some("test passphrase")).await?;
    client.acknowledge_recovery_saved().await?;
    let invite = client.issue_precode(now() + 300, Some(1)).await?;
    let viewer = NativeClient::join_with_resources(
        root.path().join("viewer"),
        &invite,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await?;
    assert_eq!(
        viewer.request_admission(&invite).await?,
        AdmissionStage::Complete
    );
    client.sync_services(viewer.address()).await?;
    let peer = viewer.status().await.node.node_id;
    client
        .set_desktop_stream_host_enabled(true, Some(Arc::new(StreamHost)))
        .await?;
    client.set_desktop_stream_member_allowed(peer, true).await?;

    let agent = new_test_agent_hub();
    let shutdown = CancellationToken::new();
    let (service_io, mut agent_io) = tokio::io::duplex(64 * 1024);
    let agent_task = tokio::spawn({
        let agent = agent.clone();
        let stop = shutdown.child_token();
        async move { agent.serve_agent_transport(service_io, 1, 1, stop).await }
    });
    let desktop = |interactive| ControlMessage::DesktopInputSnapshot {
        interactive,
        monitors: vec![Rect::new(0, 0, 800, 600)],
        cursor: Point::new(20, 20),
        refresh_hz: Vec::new(),
    };
    write_control_with_timeout(&mut agent_io, &desktop(true), WRITE_TIMEOUT).await?;
    client
        .install_desktop_input_with_hosts(Default::default(), agent.desktop_input_host(), None)
        .await?;
    client.set_desktop_input_enabled(true).await?;
    expect_capture(&mut agent_io, true).await;
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(Some("MioCubeTrayExit".into()), Some(base))?,
        agent.clone(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(client.clone())).await;
    let (tun, device) = InMemoryTun::new(TunConfig::default());
    client
        .install_test_virtual_network_tun(Arc::new(tun), false)
        .await;
    assert!(client.set_virtual_network_enabled(true).await?.running);

    // Cold start: the console agent alone is enough. No Conn #1 exists yet.
    tokio::time::timeout(AGENT_WAIT, async {
        while !client.desktop_input_status().available {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("desktop input did not become available before companion attachment");
    let mut view = viewer
        .open_desktop_stream_at(client.address(), Codec::Av1)
        .await?;
    assert!(view.parts().0.next().await?.random_access);
    let (control, conn) = hub
        .connect_control_duplex(4051, 1, shutdown.clone())
        .await?;
    use super::collab_proto::NotificationFrame;
    use miocube_types::notifications::{
        NotificationCapabilityState as Capability, NotificationHostEvent,
    };
    let (collab, session, _notification_rx) =
        attach_notification_companion(hub.clone(), 4051, shutdown.clone()).await;
    let lane = collab.conn().notification_lane().unwrap();
    assert_eq!(client.notification_status().receive, Capability::Ready);
    let sink = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let target = sink.local_addr()?;
    let consumer = client.status().await.node.node_id;
    viewer
        .set_service_rule(
            peer,
            Protocol::Tcp.service(),
            None,
            ServiceRule {
                allowed: [consumer].into(),
                ..Default::default()
            },
        )
        .await?;
    let mut whitelist = viewer.serve_whitelist();
    let mut rule = ServeRule::new(
        "tray-exit".into(),
        target.to_string(),
        target,
        Protocol::Tcp.into(),
    );
    rule.enabled = true;
    rule.allowed_peers.insert(consumer);
    whitelist.add(rule)?;
    viewer.set_serve_whitelist(whitelist).await?;
    viewer.set_forwarding_master(Protocol::Tcp, true).await?;
    let UserControlResponse::ForwardStarted { entry } = control
        .call(UserControlRequest::StartForward {
            peer: miocube_types::NodeId::from_bytes(*peer.as_bytes()),
            bind_addr: "127.0.0.1:0".into(),
            target: target.to_string(),
            protocol: ForwardProtocol::Tcp,
        })
        .await?
    else {
        panic!("expected bound forward listener")
    };
    let mut forwarded = tokio::net::TcpStream::connect(&entry.bind_addr).await?;
    forwarded.write_all(b"a").await?;
    // Keep the viewer live even if the forward takes longer than control idle.
    let mut received = tokio::time::timeout(FORWARD_WAIT, async {
        let first_byte = async {
            let (mut received, _) = sink.accept().await?;
            assert_eq!(received.read_u8().await?, b'a');
            Ok::<_, io::Error>(received)
        };
        tokio::pin!(first_byte);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                result = &mut first_byte => return result,
                _ = heartbeat.tick() => view.send(ViewerEvent::KeepAlive).await?,
            }
        }
    })
    .await
    .expect("forward did not deliver the first byte before tray exit")?;
    assert_eq!(client.desktop_stream_status().viewer, Some(peer));
    let exit = control.call(UserControlRequest::SuspendDesktopAppsForTrayExit);
    tokio::pin!(exit);
    tokio::select! {
        result = &mut exit => panic!("exit returned before companion cleared: {result:?}"),
        _ = lane.stopped.cancelled() => (),
    }
    assert!(
        !lane.send(NotificationFrame::Event(NotificationHostEvent::Ready {
            user_session: session
        }))
    );
    // No receipt yet: the desktop suspension is already committed. A
    // normal refresh must not resume it or stand in for the copy owner.
    assert!(matches!(
        exit.await?,
        UserControlResponse::CodedError { code, .. } if code == "busy"
    ));
    let _ = control_snapshot(&control).await?;
    assert_eq!(client.notification_status().receive, Capability::Suspended);
    lane.confirm_cleared();
    assert!(matches!(
        control
            .call(UserControlRequest::SuspendDesktopAppsForTrayExit)
            .await?,
        UserControlResponse::Ok
    ));
    assert_eq!(client.notification_status().visible_cards, 0);
    assert_eq!(client.notification_status().active_subscriptions, 0);
    assert_eq!(client.notification_status().receive, Capability::Suspended);
    let rejected = client.notifications().attach_bridge();
    assert!(rejected.events.is_closed());
    collab.close("tray exit").await;
    expect_capture(&mut agent_io, false).await;
    // Stay below the viewer's idle timeout: inactivity must not count as revocation.
    assert!(
        tokio::time::timeout(Duration::from_secs(4), view.parts().0.next())
            .await
            .expect("tray exit did not disconnect the active viewer")
            .is_err()
    );
    drop(view);
    control.disconnect();
    conn.await??;

    // The console can leave and return to an interactive desktop while the
    // service keeps refreshing. Neither transition is a user reopening the UI.
    for interactive in [false, true] {
        use crate::native_desktop_input::DesktopHost;
        write_control_with_timeout(&mut agent_io, &desktop(interactive), WRITE_TIMEOUT).await?;
        tokio::time::timeout(AGENT_WAIT, async {
            while agent.desktop_input_host().interactive() != interactive {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("desktop agent did not apply the interactive snapshot");
        host.ensure_desktop_hosts(&client).await;
        let stream = client.desktop_stream_status();
        assert!(stream.enabled && stream.allowed.contains(&peer));
        assert!(!stream.host_ready && stream.viewer.is_none());
        let input = client.desktop_input_status();
        assert!(input.capable && input.enabled && !input.available);
        let Err(refusal) = viewer
            .open_desktop_stream_at(client.address(), Codec::Av1)
            .await
        else {
            panic!("desktop stream reopened without a companion");
        };
        assert!(
            refusal.to_string().contains("重新打开 MioCube"),
            "{refusal}"
        );
    }
    assert!(device.is_open() && client.virtual_network_status().await.running);
    forwarded.write_all(b"b").await?;
    assert_eq!(
        tokio::time::timeout(FORWARD_WAIT, received.read_u8())
            .await
            .expect("existing forward stalled after tray exit")?,
        b'b'
    );
    drop((forwarded, received));
    assert_eq!(viewer.ping(client.address()).await?["reply"], "PONG");

    let (new_control, new_conn) = hub
        .connect_control_duplex(4052, 1, shutdown.clone())
        .await?;
    assert!(matches!(
        new_control
            .call(UserControlRequest::Ping { seq: 1 })
            .await?,
        UserControlResponse::Pong { seq: 1 }
    ));
    let (restored, next_session, _notification_rx) =
        attach_notification_companion(hub.clone(), 4052, shutdown.clone()).await;
    assert_ne!(session, next_session);
    assert_eq!(client.notification_status().receive, Capability::Ready);
    restored.close("test complete").await;
    expect_capture(&mut agent_io, true).await;
    assert!(client.desktop_input_status().available);
    let mut reopened = viewer
        .open_desktop_stream_at(client.address(), Codec::Av1)
        .await?;
    assert!(reopened.parts().0.next().await?.random_access);
    drop(reopened);
    new_control.disconnect();
    new_conn.await??;
    assert!(client.desktop_stream_status().host_ready && client.desktop_input_status().available);
    shutdown.cancel();
    agent_task.await??;
    viewer.close().await?;
    drop(client);
    host.shutdown().await;
    Ok(())
}

async fn guest_provider_and_member(
    root: &std::path::Path,
) -> Result<(Arc<NativeClient>, NativeClient), ClientError> {
    use std::net::Ipv4Addr;

    use crate::{
        manual_admission::AdmissionStage,
        resources::ResourceConfig,
        service_policy::{Service, ServiceRule, now},
    };

    let resources = ResourceConfig {
        replacement: Some(Vec::new()),
        ..Default::default()
    };
    let client = NativeClient::create_with_resources(
        root.join("service/node"),
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await?;
    client
        .export_recovery_card(Some("test recovery passphrase"))
        .await?;
    client.acknowledge_recovery_saved().await?;
    let provider = client.status().await.node.node_id;
    for service in [Service::Files, Service::Clipboard] {
        client
            .set_service_rule(
                provider,
                service,
                None,
                ServiceRule {
                    guests: true,
                    ..Default::default()
                },
            )
            .await?;
    }
    let member_invitation = client.issue_precode(now() + 300, Some(1)).await?;
    let member = NativeClient::join_with_resources(
        root.join("member"),
        &member_invitation,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await?;
    assert_eq!(
        member.request_admission(&member_invitation).await?,
        AdmissionStage::Complete
    );
    Ok((Arc::new(client), member))
}

async fn control_snapshot(control: &UserControlClient) -> Result<ServiceUiSnapshot, ClientError> {
    let UserControlResponse::UiSnapshot { snapshot } =
        control.call(UserControlRequest::GetUiSnapshot).await?
    else {
        panic!("expected companion snapshot")
    };
    Ok(*snapshot)
}

#[tokio::test]
async fn conn1_replays_saved_invitation_and_drives_only_the_new_attempt_after_disconnect()
-> Result<(), ClientError> {
    use super::user_protocol::{DeviceConfirmation, PingAction, SessionReply, SessionRequest};
    use crate::native_pairing::test_delivery::{BlockedDelivery, LocalReceiver, issuer};

    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let receiver = base.join("receiver");
    let node = receiver.join("node");
    let _local = LocalReceiver::new(node.clone());
    let shutdown = CancellationToken::new();
    let hub = |dir| {
        UserBridgeHub::with_service_node_host(
            ServiceConfig::new(None, Some(dir)).unwrap(),
            new_test_agent_hub(),
            LeaseRegistry::new(),
            ServiceLinkLog::Inactive,
            shutdown.clone(),
        )
    };
    let source = hub(base.join("source"));
    let target = hub(receiver);
    let issuer = Arc::new(issuer(&base.join("issuer")).await?);
    let source_host = source.service_node_host().unwrap();
    source_host.set_external_client(Some(issuer.clone())).await;
    let (admin, source_conn) = source
        .connect_control_duplex(5090, 1, shutdown.clone())
        .await?;
    let (control, conn) = target
        .connect_control_duplex(5091, 1, shutdown.clone())
        .await?;
    use miocube_types::host_ipc::PrecodeQuery;
    let query = PrecodeQuery {
        run_id: source.runtime_snapshot().run_id.unwrap(),
        cursor: None,
    };
    let UserControlResponse::Precodes { page: before } = admin
        .call(UserControlRequest::ListPrecodes { query })
        .await?
    else {
        panic!("missing precode inventory");
    };
    for _ in 0..2 {
        let UserControlResponse::Code { code } =
            admin.call(UserControlRequest::CreateInvitation).await?
        else {
            panic!("missing ordinary invitation");
        };
        assert!(code.starts_with(miocube_core::client_invitation::LINK));
        let invitation =
            miocube_core::client_invitation::ClientInvitation::decode(code.as_bytes())?;
        assert_eq!(invitation.address().id, issuer.address().id);
        assert!(invitation.precode_bytes()?.is_none());
    }
    let UserControlResponse::Precodes { page: after } = admin
        .call(UserControlRequest::ListPrecodes { query })
        .await?
    else {
        panic!("missing precode inventory after the ordinary invitations");
    };
    assert_eq!(after, before);
    let response = admin
        .call(UserControlRequest::CreatePrecode {
            note: None,
            ttl_secs: 3600,
            max_uses: 1,
        })
        .await?;
    let UserControlResponse::PrecodeCreated {
        invitation_text, ..
    } = response
    else {
        panic!("missing explicitly issued precode");
    };
    assert!(
        miocube_core::client_invitation::ClientInvitation::decode(invitation_text.as_bytes())?
            .precode_bytes()?
            .is_some()
    );
    let UserControlResponse::Precodes { page: issued } = admin
        .call(UserControlRequest::ListPrecodes { query })
        .await?
    else {
        panic!("missing inventory after explicit issuance");
    };
    assert_eq!(issued.entries.len(), before.entries.len() + 1);

    let UserControlResponse::Code { code } = control
        .call(UserControlRequest::StartPairing { alias: None })
        .await?
    else {
        panic!("missing pairing code")
    };
    let delivery = BlockedDelivery::publish(&issuer, &code).await?;
    let original = std::fs::read(node.join("client.invitation"))?;
    drop(delivery);
    assert!(matches!(
        admin
            .call(UserControlRequest::DeliverInvitation { pairing_text: code })
            .await?,
        UserControlResponse::Message { .. }
    ));
    assert_eq!(std::fs::read(node.join("client.invitation"))?, original);
    let wait = |stage| {
        let control = &control;
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = control_snapshot(control).await.unwrap();
                    if snapshot.stage == stage {
                        break snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let first = wait(ServiceNodeStage::WaitingApproval).await;
    let old = issuer.requests().await?.remove(0);
    issuer.reject(&old).await?;
    let rejected = wait(ServiceNodeStage::Rejected).await;
    assert_eq!(first.runtime.run_id, rejected.runtime.run_id);
    assert!(issuer.requests().await?.is_empty());
    assert!(matches!(
        control.call(UserControlRequest::RetryAdmission).await?,
        UserControlResponse::Ok
    ));
    control.disconnect();
    conn.await??;
    let requests = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let rows = issuer.requests().await.unwrap();
            if !rows.is_empty() {
                break rows;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await?;
    assert_eq!(requests.len(), 1);
    assert_ne!(requests[0].request_id, old.request_id);
    assert_eq!(requests[0].applicant, old.applicant);
    issuer.approve(&requests[0]).await?;
    let applicant = target.service_node_host().unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !applicant
            .active_client()
            .unwrap()
            .status()
            .await
            .member_ready()
        {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await?;
    assert_eq!(target.runtime_snapshot().run_id, first.runtime.run_id);

    let SessionReply::Snapshot {
        snapshot,
        sample: Some(before),
    } = admin.session(SessionRequest::Snapshot).await?
    else {
        panic!("missing sampled view")
    };
    let run_id = snapshot.runtime.run_id.unwrap();
    let peer = NodeId::from_bytes(*old.applicant.as_bytes());
    let ping = |action| SessionRequest::Ping {
        run_id,
        peer,
        token: 1,
        action,
    };
    let runtime = issuer.runtime();
    let stalled = runtime.node.lock().await;
    assert!(matches!(
        admin.session(ping(PingAction::Start)).await?,
        SessionReply::Ping { latest: None, .. }
    ));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(35)).await;
    tokio::time::resume();
    assert!(matches!(
        admin.session(ping(PingAction::Start)).await?,
        SessionReply::Ping { latest: None, .. }
    ));
    drop(stalled);
    let reading = tokio::time::timeout(Duration::from_secs(65), async {
        loop {
            if let SessionReply::Ping {
                latest: Some(reading),
                ..
            } = admin.session(ping(PingAction::Latest)).await.unwrap()
            {
                break reading;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert!(reading.sample > before);
    admin.session(ping(PingAction::Stop)).await?;
    assert!(
        matches!(admin.session(ping(PingAction::Start)).await, Err(ControlAckError::Rejected { code, .. }) if code == "conflict")
    );
    let SessionReply::Snapshot {
        sample: Some(after),
        ..
    } = admin.session(SessionRequest::Snapshot).await?
    else {
        panic!("missing sampled view")
    };
    assert!(after > reading.sample);
    let list = SessionRequest::Device {
        run_id,
        action: DeviceConfirmation::List,
    };
    assert!(matches!(
        admin.session(list.clone()).await?,
        SessionReply::Device { .. }
    ));
    source_host.set_external_client(None).await;
    source_host.set_external_client(Some(issuer.clone())).await;
    assert_ne!(source.runtime_snapshot().run_id, Some(run_id));
    assert!(
        matches!(admin.session(list).await, Err(ControlAckError::Rejected { code, .. }) if code == "conflict")
    );
    admin.disconnect();
    shutdown.cancel();
    source_conn.await??;
    applicant.shutdown().await;
    source_host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn companion_cancel_and_failed_pair_open_keep_the_published_node() -> Result<(), ClientError>
{
    use crate::native_pairing::test_delivery::{BlockedDelivery, LocalReceiver, issuer};

    let tmp = tempfile::tempdir()?;
    let issuer = Arc::new(issuer(&tmp.path().join("issuer")).await?);
    for fail_open in [false, true] {
        let data = tmp
            .path()
            .canonicalize()?
            .join(if fail_open { "failed" } else { "cancelled" });
        let _receiver = LocalReceiver::new(data.join("node"));
        let shutdown = CancellationToken::new();
        let hub = UserBridgeHub::with_service_node_host(
            ServiceConfig::new(None, Some(data.clone()))?,
            new_test_agent_hub(),
            LeaseRegistry::new(),
            ServiceLinkLog::Inactive,
            shutdown.clone(),
        );
        let host = hub.service_node_host().unwrap();
        let (control, conn) = hub
            .connect_control_duplex(5081, 1, shutdown.clone())
            .await?;
        let start = UserControlRequest::StartPairing { alias: None };
        let UserControlResponse::Code { code } = control.call(start.clone()).await? else {
            panic!("expected first pairing");
        };
        let receiver = crate::invitation_pairing::PairingInfo::decode(code.as_bytes())?.receiver();
        control.disconnect();
        conn.await??;
        let (readonly_io, readonly_task) =
            spawn_hub_connection_with_identity(&hub, 5082, 1, shutdown.clone(), || {
                AuthenticatedCompanion::for_duplex(
                    "S-1-5-21-1-2-3-1000",
                    CliPrivilegeTier::ReadOnlyUser,
                )
            });
        let readonly = UserControlClient::connect_stream(readonly_io, 5082, 1).await?;
        let read = control_snapshot(&readonly).await?;
        assert_eq!(read.stage, ServiceNodeStage::Pairing);
        assert!(read.pairing_code.is_none());
        readonly.disconnect();
        readonly_task.await?;

        let (control, conn) = hub
            .connect_control_duplex(5083, 1, shutdown.clone())
            .await?;
        let reattached = control_snapshot(&control).await?;
        assert_eq!(reattached.stage, ServiceNodeStage::Pairing);
        let code = reattached
            .pairing_code
            .expect("Admin reattaches to the existing listener");
        assert_eq!(
            crate::invitation_pairing::PairingInfo::decode(code.as_bytes())?.receiver(),
            receiver
        );
        assert!(matches!(
            control.call(UserControlRequest::CancelPairing).await?,
            UserControlResponse::Ok
        ));
        let fresh = control_snapshot(&control).await?;
        assert_eq!(fresh.stage, ServiceNodeStage::New);
        assert!(fresh.pairing_code.is_none());

        let UserControlResponse::Code { code } = control.call(start).await? else {
            panic!("expected successor pairing")
        };
        let delivery = BlockedDelivery::publish(&issuer, &code).await?;
        let pairing = control_snapshot(&control).await?;
        assert_eq!(pairing.stage, ServiceNodeStage::Pairing);
        assert!(pairing.pairing_code.is_some());
        if fail_open {
            let key = data.join("node/node.key");
            let held = data.join("held-key");
            std::fs::rename(&key, &held)?;
            delivery.acknowledge().await?;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let snapshot = control_snapshot(&control).await.unwrap();
                    match snapshot.stage {
                        ServiceNodeStage::Paused => break,
                        ServiceNodeStage::Pairing | ServiceNodeStage::Starting => {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        stage => panic!("unexpected stage: {stage:?}"),
                    }
                }
            })
            .await?;
            std::fs::rename(held, key)?;
        } else {
            assert!(matches!(
                control.call(UserControlRequest::CancelPairing).await?,
                UserControlResponse::Ok
            ));
            delivery.cancelled().await;
        }
        let paused = control_snapshot(&control).await?;
        assert_eq!(paused.stage, ServiceNodeStage::Paused);
        assert!(paused.pairing_code.is_none());
        assert_eq!(paused.last_error.is_some(), fail_open);
        assert!(crate::client_host::HostLease::acquire(data.join("node")).is_err());
        control.disconnect();
        shutdown.cancel();
        conn.await??;
        host.shutdown().await;
    }
    Arc::try_unwrap(issuer).ok().unwrap().close().await?;
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn cli_pipe_and_companion_agree_after_either_cancels_before_save_reply()
-> Result<(), ClientError> {
    use crate::{
        local_api::{
            LocalApiConnectionContext, LocalApiServer, connect_and_call,
            tests::{assert_pairing_resumed, connect, context, status},
        },
        native_pairing::test_delivery::{BlockedDelivery, LocalReceiver, issuer},
        windows_service::ipc::{
            PipeRole, create_hardened_named_pipe_server, open_named_pipe_client,
            validate_cli_pipe_client,
        },
    };
    use miocube_types::host_ipc::{
        LocalApiHostMode, LocalApiRequest as Request, LocalApiResponse as Response, LocalApiStage,
    };

    for cli_cancel in [false, true] {
        let tmp = tempfile::tempdir()?;
        let issuer = Arc::new(issuer(&tmp.path().join("issuer")).await?);
        let data = tmp
            .path()
            .canonicalize()?
            .join(if cli_cancel { "cli" } else { "nsh" });
        let _receiver = LocalReceiver::new(data.join("node"));
        let shutdown = CancellationToken::new();
        let config = ServiceConfig::new(
            Some(format!("MioCubePairTest{}", std::process::id())),
            Some(data.clone()),
        )?;
        let name = config.cli_pipe_name();
        let leases = LeaseRegistry::new();
        let hub = UserBridgeHub::with_service_node_host(
            config,
            new_test_agent_hub(),
            leases.clone(),
            ServiceLinkLog::Inactive,
            shutdown.clone(),
        );
        let host = hub.service_node_host().unwrap();
        let (control, conn) = hub
            .connect_control_duplex(5082, 1, shutdown.clone())
            .await?;
        let api =
            LocalApiServer::new_unconfigured(data, LocalApiHostMode::WindowsService, None, leases)
                .with_host_hooks(host.clone());

        // The independent reader uses the real CLI pipe with per-message
        // token validation. Drive writes on a separate owner MCIP stream.
        let pipe = create_hardened_named_pipe_server(&name, PipeRole::Cli, true)?;
        let mut reader = open_named_pipe_client(&name)?;
        pipe.connect().await?;
        let server = api.clone();
        let stop = shutdown.child_token();
        let task = tokio::spawn(async move {
            server
                .serve_stream(
                    pipe,
                    |pipe| {
                        Ok(LocalApiConnectionContext {
                            tier: validate_cli_pipe_client(pipe, None)?.into(),
                            caller_id: "reader".into(),
                            transport_label: "windows-service-pipe".into(),
                        })
                    },
                    stop,
                )
                .await
        });
        let (mut cli, writer) = connect(Arc::new(api), |_| Ok(context(LocalApiAccessTier::Admin)));
        let UserControlResponse::Code { code } = control
            .call(UserControlRequest::StartPairing { alias: None })
            .await?
        else {
            panic!("expected pairing")
        };
        let delivery = BlockedDelivery::publish(&issuer, &code).await?;
        let node = delivery.node;
        status(&mut reader, LocalApiStage::Pairing).await;
        if cli_cancel {
            assert!(matches!(
                connect_and_call(&mut cli, Request::PairCancel).await?,
                Response::Ok
            ));
        } else {
            assert!(matches!(
                control.call(UserControlRequest::CancelPairing).await?,
                UserControlResponse::Ok
            ));
        }
        delivery.cancelled().await;
        status(&mut reader, LocalApiStage::Down).await;
        let paused = control_snapshot(&control).await?;
        assert_eq!(paused.stage, ServiceNodeStage::Paused);
        assert!(paused.pairing_code.is_none());
        assert!(matches!(
            connect_and_call(&mut cli, Request::Up).await?,
            Response::Ok
        ));
        assert_pairing_resumed(&mut reader, node, &issuer).await;
        let pending = control_snapshot(&control).await?;
        assert_eq!(pending.stage, ServiceNodeStage::WaitingApproval);
        assert!(pending.pairing_code.is_none());
        drop(cli);
        writer.await??;
        control.disconnect();
        shutdown.cancel();
        task.await??;
        drop(reader);
        conn.await??;
        host.shutdown().await;
        Arc::try_unwrap(issuer).ok().unwrap().close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn companion_only_shows_pending_applicants_after_replacement_qualification()
-> Result<(), ClientError> {
    use crate::{
        manual_admission::AdmissionStage, native_network::NativeNetwork, resources::ResourceConfig,
    };
    use std::net::Ipv4Addr;

    async fn snapshot(control: &UserControlClient, stage: ServiceNodeStage) -> ServiceUiSnapshot {
        let UserControlResponse::UiSnapshot { snapshot } = control
            .call(UserControlRequest::GetUiSnapshot)
            .await
            .unwrap()
        else {
            panic!("expected UI snapshot");
        };
        assert_eq!(snapshot.stage, stage);
        if stage != ServiceNodeStage::Ready {
            assert!(snapshot.requests.is_empty());
            assert!(snapshot.runtime.features.is_none());
        }
        *snapshot
    }

    let temp = tempfile::tempdir()?;
    let base = temp.path();
    let (source, peer) = guest_provider_and_member(base).await?;
    let invitation = source.invitation().await?;
    let applicant = NativeClient::join_with_resources(
        base.join("applicant"),
        &invitation,
        Ipv4Addr::LOCALHOST,
        ResourceConfig {
            replacement: Some(Vec::new()),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        applicant.request_admission(&invitation).await?,
        AdmissionStage::AwaitingApproval
    );
    let request = source.requests().await?.pop().unwrap();
    assert_eq!(request.applicant, applicant.status().await.node.node_id);
    applicant.close().await?;
    Arc::into_inner(source).unwrap().close().await?;
    let original = base.join("service/node");
    let restored = base.join("restored");
    NativeNetwork::open(&original)
        .await?
        .create_backup(&restored)
        .await?;

    // Drive peer contact explicitly between two reads of the same installed client.
    let work = CancellationToken::new();
    work.cancel();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(
            Some("MioCubeReplacementTest".into()),
            Some(base.join("host")),
        )?,
        new_test_agent_hub(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        work,
    );
    let host = hub.service_node_host().unwrap();
    let client = Arc::new(NativeClient::open(&restored, Ipv4Addr::LOCALHOST).await?);
    host.set_external_client(Some(client.clone())).await;
    let conn = CancellationToken::new();
    let (control, server) = hub.connect_control_duplex(5061, 1, conn.clone()).await?;
    let waiting = snapshot(&control, ServiceNodeStage::RestoringAuthorization).await;
    assert!(waiting.administrator && waiting.holds_genesis);
    client.complete_node_replacement(peer.address()).await?;
    let ready = snapshot(&control, ServiceNodeStage::Ready).await;
    assert_eq!(ready.requests.len(), 1);
    assert_eq!(ready.requests[0].applicant, request.applicant.to_string());
    assert_eq!(ready.requests[0].id, hex::encode(request.request_id));

    let local = client.status().await.node.node_id;
    let leave = client
        .propose_device_operation(DeviceAction::Leave, local)
        .await?;
    client
        .confirm_device_operation(serde_json::from_value(leave["operation"]["id"].clone())?)
        .await?;
    host.set_external_client(None).await;
    Arc::into_inner(client).unwrap().close().await?;
    let removed = base.join("removed");
    NativeNetwork::open(restored)
        .await?
        .create_backup(&removed)
        .await?;
    let client = NativeClient::open(removed, Ipv4Addr::LOCALHOST).await?;
    assert!(!client.status().await.replacement_ready);
    host.set_external_client(Some(Arc::new(client))).await;
    snapshot(&control, ServiceNodeStage::Removed).await;
    conn.cancel();
    server.await??;
    host.shutdown().await;
    peer.close().await?;
    Ok(())
}

async fn conn1_guest_rows(control: &UserControlClient) -> Result<Vec<GuestSummary>, ClientError> {
    let UserControlResponse::Guests { guests } =
        control.call(UserControlRequest::ListGuests).await?
    else {
        panic!("expected guest inventory");
    };
    let UserControlResponse::UiSnapshot { snapshot } =
        control.call(UserControlRequest::GetUiSnapshot).await?
    else {
        panic!("expected UI snapshot");
    };
    assert_eq!(
        snapshot.runtime.features.as_ref().unwrap().guests.as_ref(),
        Some(&guests)
    );
    Ok(guests)
}

#[tokio::test]
async fn conn1_demoting_a_guest_issuer_only_deactivates_its_own_grant() -> Result<(), ClientError> {
    use crate::service_policy::{ServiceAction, now};

    let temp = tempfile::tempdir()?;
    let (provider, member) = guest_provider_and_member(temp.path()).await?;
    let target = member.status().await.node.node_id;
    let change_role = async |action| -> Result<(), ClientError> {
        let proposal = provider.propose_device_operation(action, target).await?;
        let id = serde_json::from_value(proposal["operation"]["id"].clone())?;
        provider.confirm_device_operation(id).await?;
        Ok(())
    };
    change_role(DeviceAction::AppointAdministrator).await?;
    member.sync_services(provider.address()).await?;

    let guest = SigningKey::generate().verifying_key();
    let expires = now() + 300;
    let bind = async |issuer: &NativeClient| -> Result<DigestId, ClientError> {
        let invitation = issuer.issue_guest(provider.address(), expires).await?.id();
        issuer
            .runtime()
            .policy
            .apply(ServiceAction::BindGuest { invitation, guest })
            .await?;
        Ok(DigestId::from_bytes(*invitation.as_bytes()))
    };
    let own = bind(&provider).await?;
    let delegated = bind(&member).await?;
    provider.sync_services(member.address()).await?;
    let shutdown = CancellationToken::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(
            Some("MioCubeIssuersTest".into()),
            Some(temp.path().join("service")),
        )?,
        new_test_agent_hub(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(provider.clone())).await;
    let (io, conn1) = spawn_hub_connection_with_identity(&hub, 5059, 1, shutdown.clone(), || {
        AuthenticatedCompanion::for_duplex("S-1-5-21-1-2-3-1000", CliPrivilegeTier::ReadOnlyUser)
    });
    let control = UserControlClient::connect_stream(io, 5059, 1).await?;
    let mut expected = conn1_guest_rows(&control).await?;
    assert_eq!(expected.len(), 2);
    assert_ne!(own, delegated);
    for id in [own, delegated] {
        let row = expected.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.node, Some(NodeId::from_bytes(*guest.as_bytes())));
        assert_eq!(row.service, AclService::Files);
        assert!(row.active && !row.ended);
    }
    assert_eq!(
        control
            .call(UserControlRequest::RevokeGuest { id: own })
            .await?
            .local_api_error_code(),
        Some(LocalApiErrorCode::PermissionDenied)
    );
    change_role(DeviceAction::DemoteAdministrator).await?;
    let row = expected.iter_mut().find(|row| row.id == delegated).unwrap();
    row.active = false;
    assert_eq!(conn1_guest_rows(&control).await?, expected);
    control.disconnect();
    shutdown.cancel();
    conn1.await?;
    drop(provider);
    host.shutdown().await;
    member.close().await?;
    Ok(())
}

async fn revoke_during_guest_transfer(
    hub: &Arc<UserBridgeHub>,
    control: &UserControlClient,
    provider: &NativeClient,
    guest: &NativeClient,
    id: DigestId,
) -> Result<(), ClientError> {
    use crate::{
        data_stream::DataStream,
        file_transfer::{self, FileError, FileOffer, FileScope, FileState, FileTaskStatus, Reply},
        windows_service::{
            collab_files::{CompanionFileDataClient, LocalFsFileStorageBackend},
            ipc::{
                ControlMessage, FrameReader, IPC_VERSION, PipeRole, WRITE_TIMEOUT,
                write_control_with_timeout,
            },
        },
    };
    use tokio::time::{sleep, timeout};

    // Use the provider's actual companion storage so the receive is already
    // writing bytes when the operator ends the grant on Conn #1.
    let wait = Duration::from_secs(10);
    let inbox = tempfile::tempdir()?;
    let cancel = CancellationToken::new();
    let (mut pipe, conn4) = spawn_hub_connection(hub, 5056, 1, cancel.clone());
    write_control_with_timeout(
        &mut pipe,
        &ControlMessage::Hello {
            role: PipeRole::UserFileData,
            pid: 5056,
            session_id: 1,
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await?;
    assert!(matches!(
        timeout(wait, FrameReader::new().read_control(&mut pipe)).await??,
        ControlMessage::Welcome { .. }
    ));
    let storage = LocalFsFileStorageBackend::new(Some(inbox.path().to_owned()));
    let companion = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            CompanionFileDataClient::new(Arc::new(storage))
                .run(pipe, cancel)
                .await
        }
    });
    timeout(wait, async {
        while !hub.file_data_hub().is_attached() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(matches!(
        control
            .call(UserControlRequest::SetFilesEnabled { enabled: true })
            .await?,
        UserControlResponse::Ok
    ));
    let connection = guest
        .runtime()
        .resources
        .connect(provider.address(), file_transfer::FILE_ALPN)
        .await?;
    let mut stream = DataStream::open(&connection).await?;
    let grant = crate::protocol_types::digest(id);
    file_transfer::open_guest_files(
        &mut stream,
        Some(grant),
        FileScope::Original(Some(grant)),
        |candidate| candidate == grant,
    )
    .await?;
    let offer = FileOffer {
        id: "ab".repeat(16),
        name: "guest.txt".into(),
        size: 3,
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        tree_entries: None,
        selected_destination: false,
    };
    let wait_for = async |matches: fn(&FileTaskStatus) -> bool| {
        timeout(wait, async {
            loop {
                if let Some(task) = provider
                    .file_tasks()
                    .into_iter()
                    .find(|task| task.id == offer.id && matches(task))
                {
                    return task;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
    };
    stream.write_control(&offer).await?;
    wait_for(|t| t.state == FileState::AwaitingApproval).await?;
    assert!(provider.approve_file(&offer.id)?);
    assert!(matches!(
        stream.read_control().await?,
        Reply::Ready { offset: 0 }
    ));
    stream.write_chunk(b"a").await?;
    wait_for(|t| t.state == FileState::Transferring && t.bytes == 1).await?;
    assert!(matches!(
        control.call(UserControlRequest::RevokeGuest { id }).await?,
        UserControlResponse::Ok
    ));
    timeout(wait, connection.closed()).await?;
    let stopped = wait_for(|t| t.state.terminal()).await?;
    assert_eq!(stopped.error, Some(FileError::AccessRevoked));
    assert!(stopped.receipt.is_none());
    assert!(!inbox.path().join(&offer.name).exists());
    cancel.cancel();
    conn4.await?;
    let _ = companion.await?;
    Ok(())
}

#[tokio::test]
async fn conn1_timed_guests_and_remote_provider_policy_survive_native_reload()
-> Result<(), ClientError> {
    use crate::service_policy::{GuestInvitation, GuestPhase, Service, ServiceAction, now};
    use std::net::Ipv4Addr;

    let temp = tempfile::tempdir()?;
    let base = temp.path().join("service");
    let node_dir = base.join("node");
    let (client, member) = guest_provider_and_member(temp.path()).await?;
    // Admission alone doesn't publish a Files row. Sync a signed declaration
    // without creating a rule so the first edit observes an empty revision.
    member.disable_files().await?;
    client.sync_services(member.address()).await?;
    let member_key = member.status().await.node.node_id;
    let member_id = NodeId::from_bytes(*member_key.as_bytes());
    let provider = member_key.to_string();
    let setup = |shutdown: CancellationToken| {
        UserBridgeHub::with_service_node_host(
            ServiceConfig::new(Some("MioCubeF56Test".into()), Some(base.clone())).unwrap(),
            new_test_agent_hub(),
            LeaseRegistry::new(),
            ServiceLinkLog::Inactive,
            shutdown,
        )
    };
    let shutdown = CancellationToken::new();
    let hub = setup(shutdown.clone());
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(client.clone())).await;
    let (io, conn1) = spawn_hub_connection_with_identity(&hub, 5056, 1, shutdown.clone(), || {
        AuthenticatedCompanion::for_duplex(
            "S-1-5-21-1-2-3-1000",
            CliPrivilegeTier::AuthorizedOperator,
        )
    });
    let control = UserControlClient::connect_stream(io, 5056, 1).await?;

    for (services, ttl_secs, expected) in [
        (vec![], 60, LocalApiErrorCode::InvalidArgument),
        (
            vec!["files".to_owned(), "clipboard".to_owned()],
            60,
            LocalApiErrorCode::InvalidArgument,
        ),
        (
            vec!["files".to_owned()],
            0,
            LocalApiErrorCode::InvalidArgument,
        ),
        (
            vec!["terminal".to_owned()],
            60,
            LocalApiErrorCode::PermissionDenied,
        ),
    ] {
        assert_eq!(
            control
                .call(UserControlRequest::CreateGuestInvitation {
                    alias: None,
                    services,
                    ttl_secs,
                })
                .await?
                .local_api_error_code(),
            Some(expected)
        );
    }

    let before = now();
    let created = control
        .call(UserControlRequest::CreateGuestInvitation {
            alias: Some("Visiting laptop".into()),
            services: vec!["files".into()],
            ttl_secs: 300,
        })
        .await?;
    let UserControlResponse::GuestInvitationCreated {
        invitation_text,
        guest_id,
        expires_at_unix_ms,
    } = created
    else {
        panic!("expected a signed guest invitation, got {created:?}")
    };
    let invitation = GuestInvitation::decode(invitation_text.as_str().as_bytes())?;
    assert_eq!(invitation.id().to_string(), guest_id);
    assert_eq!(invitation.details()?.service, Service::Files);
    assert_eq!(invitation.details()?.expires * 1000, expires_at_unix_ms);
    assert!(((before + 300) * 1000..=(now() + 300) * 1000).contains(&expires_at_unix_ms));
    let files_id = guest_id.parse::<DigestId>()?;
    let pending = conn1_guest_rows(&control).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, files_id);
    assert!(pending[0].node.is_none() && !pending[0].active && !pending[0].ended);

    let guest_shutdown = CancellationToken::new();
    let guest_hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(
            Some("MioCubeGuestJoinTest".into()),
            Some(temp.path().join("guest")),
        )?,
        new_test_agent_hub(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        guest_shutdown.clone(),
    );
    let guest_host = guest_hub.service_node_host().unwrap();
    let (guest_control, guest_conn) = guest_hub
        .connect_control_duplex(5058, 1, guest_shutdown.clone())
        .await?;
    for (invitation_text, alias, expected) in [
        (
            "miocube://guest/invalid".into(),
            None,
            "invalid guest invitation",
        ),
        (
            invitation_text.as_str().to_owned(),
            Some("different alias".into()),
            "the native guest join does not accept a device alias",
        ),
    ] {
        assert!(matches!(
            guest_control.call(UserControlRequest::JoinTeam { invitation_text, alias }).await?,
            UserControlResponse::CodedError { code, message }
                if code == "invalid_argument" && message == expected
        ));
    }
    assert!(guest_host.active_client().is_none());
    assert!(matches!(
        guest_control
            .call(UserControlRequest::JoinTeam {
                invitation_text: format!("  {}\n", invitation_text.as_str()),
                alias: None,
            })
            .await?,
        UserControlResponse::Ok
    ));
    let guest = guest_host
        .active_client()
        .expect("guest node was installed");
    // The host's own generation worker must redeem the link, without a
    // separate client-side redemption call.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let response = guest_control
                .call(UserControlRequest::GetUiSnapshot)
                .await?;
            if matches!(response, UserControlResponse::UiSnapshot { snapshot }
                if snapshot.stage == ServiceNodeStage::Guest(GuestPhase::Active)
                    && snapshot.files.is_some() && snapshot.runtime.features.is_some())
            {
                return Ok::<_, crate::native_client::ClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;
    let guest_key = guest.status().await.node.node_id;
    let guest_node = NodeId::from_bytes(*guest_key.as_bytes());
    let UserControlResponse::GuestInvitationCreated {
        guest_id: clipboard_id,
        ..
    } = control
        .call(UserControlRequest::CreateGuestInvitation {
            alias: Some("Clipboard only".into()),
            services: vec!["clipboard".into()],
            ttl_secs: 300,
        })
        .await?
    else {
        panic!("expected a second invitation");
    };
    // The guest profile keeps Files selected. Sign the second binding on
    // the issuer without replacing the guest's active Files profile.
    let clipboard_id = clipboard_id.parse::<DigestId>()?;
    client
        .runtime()
        .policy
        .apply(ServiceAction::BindGuest {
            invitation: crate::protocol_types::digest(clipboard_id),
            guest: guest_key,
        })
        .await?;
    let mut expected = conn1_guest_rows(&control).await?;
    assert_eq!(expected.len(), 2);
    assert_ne!(files_id, clipboard_id);
    for (id, service, alias) in [
        (files_id, AclService::Files, "Visiting laptop"),
        (clipboard_id, AclService::Clipboard, "Clipboard only"),
    ] {
        let row = expected.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.node, Some(guest_node));
        assert_eq!(row.service, service);
        assert_eq!(row.alias.as_deref(), Some(alias));
        assert!(row.active && !row.ended);
    }

    // A device ID has the same wire length as a digest, but selects no grant.
    assert_eq!(
        control
            .call(UserControlRequest::RevokeGuest {
                id: DigestId::from_bytes(*guest_node.as_bytes()),
            })
            .await?
            .local_api_error_code(),
        Some(LocalApiErrorCode::NotFound)
    );
    assert_eq!(conn1_guest_rows(&control).await?, expected);
    let files = expected.iter_mut().find(|row| row.id == files_id).unwrap();
    assert_eq!(files.expires_at_unix_ms, expires_at_unix_ms);
    revoke_during_guest_transfer(&hub, &control, &client, &guest, files.id).await?;
    files.active = false;
    files.ended = true;
    assert_eq!(conn1_guest_rows(&control).await?, expected);

    let read_policy = || async {
        let UserControlResponse::RemoteAcl { snapshot } = control
            .call(UserControlRequest::QueryRemoteProviderPolicies)
            .await
            .unwrap()
        else {
            panic!("expected provider ACL")
        };
        snapshot
            .services
            .into_iter()
            .find(|row| row.provider == member_id && row.service == AclService::Files)
            .expect("missing synchronized member Files policy")
    };
    let original = read_policy().await;
    assert_eq!(original.enabled, Some(false));
    assert_eq!(original.saved_revision, None);
    assert!(!original.allowed);
    assert!(matches!(
        control.call(original.edit(true)).await?,
        UserControlResponse::Ok
    ));
    assert!(
        matches!(control.call(UserControlRequest::GetRemoteProviderPolicies).await?,
        UserControlResponse::RemoteProviderPolicies { policies } if policies.iter().any(|entry|
            entry.provider == provider && entry.scope == "files" && entry.allowed))
    );
    let latest = read_policy().await;
    assert_eq!(
        control
            .call(original.edit(false))
            .await?
            .local_api_error_code(),
        Some(LocalApiErrorCode::Conflict)
    );
    assert_eq!(read_policy().await.saved_revision, latest.saved_revision);
    assert!(matches!(
        control.call(latest.edit(false)).await?,
        UserControlResponse::Ok
    ));
    use miocube_types::host_ipc::{AclService, ForwardProtocol};
    let UserControlResponse::RemoteAcl { snapshot } = control
        .call(UserControlRequest::QueryRemoteProviderPolicies)
        .await?
    else {
        panic!("expected the remote ACL query");
    };
    let remote_file = snapshot
        .services
        .iter()
        .find(|row| row.provider == member_id && row.service == AclService::Files)
        .unwrap();
    assert!(!remote_file.allowed);
    assert!(remote_file.saved_revision.is_some());

    assert!(matches!(
        control
            .call(UserControlRequest::SetLocalServicePeerRule {
                service: AclService::Files,
                peer: member_id,
                allowed: true,
            })
            .await?,
        UserControlResponse::Ok
    ));
    let target = "127.0.0.1:8080".to_owned();
    assert!(matches!(
        control
            .call(UserControlRequest::AddServeRule {
                target: target.clone(),
                label: Some("example".into()),
                allowed_peers: vec![member_id],
            })
            .await?,
        UserControlResponse::Ok
    ));
    let UserControlResponse::UiSnapshot { snapshot } =
        control.call(UserControlRequest::GetUiSnapshot).await?
    else {
        panic!("expected the feature snapshot");
    };
    let features = snapshot.runtime.features.as_ref().unwrap();
    let files = features
        .local_acl
        .as_ref()
        .unwrap()
        .services
        .iter()
        .find(|row| row.service == AclService::Files)
        .unwrap();
    assert!(!files.members_default_allow);
    assert_eq!(files.peer_rules.get(&member_id), Some(&true));
    assert_eq!(features.guests.as_ref(), Some(&expected));
    assert!(!serde_json::to_string(features)?.contains(invitation_text.as_str()));

    let id = features.serve_rules.as_ref().unwrap()[0].id.clone();
    assert!(matches!(
        control
            .call(UserControlRequest::SetServeRuleEnabled {
                id: id.clone(),
                enabled: false
            })
            .await?,
        UserControlResponse::Ok
    ));
    assert!(matches!(
        control
            .call(UserControlRequest::RemoveServeRule { id })
            .await?,
        UserControlResponse::Ok
    ));
    let UserControlResponse::ForwardStarted { entry } = control
        .call(UserControlRequest::StartForward {
            peer: member_id,
            bind_addr: "127.0.0.1:0".into(),
            target,
            protocol: ForwardProtocol::Tcp,
        })
        .await?
    else {
        panic!("expected a bound listener");
    };
    assert!(
        tokio::net::TcpListener::bind(&entry.bind_addr)
            .await
            .is_err()
    );
    assert!(matches!(
        control
            .call(UserControlRequest::StopForward { id: entry.id })
            .await?,
        UserControlResponse::Ok
    ));
    assert!(
        tokio::net::TcpListener::bind(&entry.bind_addr)
            .await
            .is_ok()
    );

    drop(guest);
    guest_control.disconnect();
    guest_shutdown.cancel();
    guest_conn.await??;
    guest_host.shutdown().await;
    member.close().await?;
    drop(client);
    control.disconnect();
    shutdown.cancel();
    conn1.await?;
    host.shutdown().await;

    let shutdown = CancellationToken::new();
    let hub = setup(shutdown.clone());
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(Arc::new(
        NativeClient::open(&node_dir, Ipv4Addr::LOCALHOST).await?,
    )))
    .await;
    let (control, conn1) = hub
        .connect_control_duplex(5056, 1, shutdown.clone())
        .await?;
    assert!(
        matches!(control.call(UserControlRequest::GetRemoteProviderPolicies).await?,
        UserControlResponse::RemoteProviderPolicies { policies } if policies.iter().any(|entry|
            entry.provider == provider && entry.scope == "files" && !entry.allowed))
    );
    assert_eq!(conn1_guest_rows(&control).await?, expected);
    control.disconnect();
    shutdown.cancel();
    conn1.await??;
    host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn conn1_host_features_publish_inventory_and_encrypted_backup_without_user_paths()
-> Result<(), crate::native_client::ClientError> {
    use crate::{
        local_api::host_features, native_client::NativeClient,
        recovery_card::PlaintextPaperConfirmation, resources::ResourceConfig,
    };
    use miocube_types::host_ipc::{AclService, PrecodeState};
    use std::net::Ipv4Addr;

    let temp = tempfile::tempdir()?;
    let base = temp.path().join("service");
    let native_dir = base.join("node");
    let client = Arc::new(
        NativeClient::create_with_resources(
            &native_dir,
            Ipv4Addr::LOCALHOST,
            ResourceConfig {
                replacement: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await?,
    );
    let card = client
        .render_recovery_paper(PlaintextPaperConfirmation::Confirmed)
        .await?;
    client.mark_recovery_exported().await?;
    client.acknowledge_recovery_saved().await?;
    // Backup v2 base64-encodes the original and then the ciphertext (4/3 twice).
    // Size the signed body itself to cross one MCIP frame, without padding.
    const BODY_BYTES: usize = crate::local_frame::MAX_FRAME_BYTES * 9 / 16 + 1;
    let (identity, originals) = {
        let runtime = client.runtime();
        let mut node = runtime.node.lock().await;
        let record = crate::management_auth::fixtures::author(
            &node.store.authorization(),
            &node.node_key,
            crate::daily_management::ManagementAction::AddMember(
                SigningKey::generate().verifying_key(),
            ),
            None,
            [42; 16],
            Some(&vec![255; BODY_BYTES]),
        );
        node.commit_management_record(record).await?;
        (node.status().node_id, node.store.applied_records().await?)
    };
    let expected_network: miocube_types::NetworkId = client.status().await.node.anchor.into();
    let shutdown = CancellationToken::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(Some("MioCubeStage0BTest".into()), Some(base)).unwrap(),
        new_test_agent_hub(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(client)).await;
    let admin = Arc::new(AtomicBool::new(true));
    let (pipe, conn1) = spawn_hub_connection_with_identity(&hub, 5057, 1, shutdown.clone(), {
        let admin = admin.clone();
        move || {
            let admin = admin.clone();
            AuthenticatedCompanion {
                sid: "S-1-5-21-1-2-3-1000".into(),
                request_privilege: Box::new(move |_| {
                    Ok(if admin.load(Ordering::Acquire) {
                        CliPrivilegeTier::Admin
                    } else {
                        CliPrivilegeTier::AuthorizedOperator
                    })
                }),
            }
        }
    });
    let control = UserControlClient::connect_stream(pipe, 5057, 1).await?;

    #[cfg(windows)]
    {
        assert!(matches!(
            control.call(UserControlRequest::PauseNetwork).await?,
            UserControlResponse::Ok
        ));
        let UserControlResponse::UiSnapshot { snapshot } =
            control.call(UserControlRequest::GetUiSnapshot).await?
        else {
            panic!("expected the paused host snapshot");
        };
        assert_eq!(snapshot.stage, ServiceNodeStage::Paused);
        assert!(snapshot.runtime.features.is_none());
        assert!(matches!(
            control.call(UserControlRequest::RunNetcheck).await?,
            UserControlResponse::Netcheck(report) if report.diagnostics_redacted && !report.udp_available && report.relays.is_empty()
        ));
        assert!(matches!(
            control.call(UserControlRequest::ResumeNetwork).await?,
            UserControlResponse::Ok
        ));
        let UserControlResponse::UiSnapshot { snapshot } =
            control.call(UserControlRequest::GetUiSnapshot).await?
        else {
            panic!("expected the resumed host snapshot");
        };
        assert_eq!(snapshot.stage, ServiceNodeStage::Ready);
        assert_eq!(snapshot.network_anchor, Some(expected_network));
    }

    let report = control.call(UserControlRequest::RunNetcheck).await?;
    assert!(
        matches!(report, UserControlResponse::Netcheck(report) if report.diagnostics_redacted &&
        report.ipv4.iter().chain(&report.ipv6).all(|endpoint| endpoint.address.port() == 0))
    );
    let invalid = control
        .call(UserControlRequest::SetLocalServiceEnabled {
            service: AclService::Files,
            enabled: true,
        })
        .await?;
    assert!(
        matches!(invalid, UserControlResponse::CodedError { code, .. } if code == super::collab_files::ERR_NO_INTERACTIVE_COMPANION)
    );
    assert!(matches!(
        control.call(UserControlRequest::QueryRemoteProviderPolicies).await?,
        UserControlResponse::RemoteAcl { snapshot } if snapshot.services.is_empty()
    ));

    let UserControlResponse::PrecodeCreated {
        id,
        invitation_text,
    } = control
        .call(UserControlRequest::CreatePrecode {
            note: Some("Temporary setup".into()),
            ttl_secs: 300,
            max_uses: 1,
        })
        .await?
    else {
        panic!("expected a precode receipt");
    };
    let UserControlResponse::UiSnapshot { snapshot } =
        control.call(UserControlRequest::GetUiSnapshot).await?
    else {
        panic!("expected the host inventory");
    };
    let features = snapshot.runtime.features.as_ref().unwrap();
    let services = &features.local_acl.as_ref().unwrap().services;
    assert_eq!(services.len(), 9);
    assert!(
        services
            .iter()
            .any(|row| row.service == AclService::Notifications)
    );
    let run_id = snapshot.runtime.run_id.unwrap();
    let inventory = |run_id| UserControlRequest::ListPrecodes {
        query: miocube_types::host_ipc::PrecodeQuery {
            run_id,
            cursor: None,
        },
    };
    assert!(
        !serde_json::to_value(features)?
            .as_object()
            .unwrap()
            .contains_key("precodes")
    );
    assert_eq!(
        control
            .call(inventory(miocube_types::host_ipc::NodeRunId([0; 16])))
            .await?
            .local_api_error_code(),
        Some(miocube_types::host_ipc::LocalApiErrorCode::Conflict)
    );
    let UserControlResponse::Precodes { page } = control.call(inventory(run_id)).await? else {
        panic!("missing independently paged inventory");
    };
    assert_eq!(page.run_id, run_id);
    assert!(page.next_query().is_none());
    let revision = page.revision;
    let precodes = page.entries;
    assert_eq!(precodes[0].id, id);
    assert_eq!(precodes[0].note.as_deref(), Some("Temporary setup"));
    assert_eq!(precodes[0].state, PrecodeState::Active);
    assert!(matches!(
        control
            .call(UserControlRequest::RevokePrecode { id })
            .await?,
        UserControlResponse::Ok
    ));

    assert_eq!(snapshot.network_anchor, Some(expected_network));
    assert!(
        serde_json::from_str::<UserControlRequest>(
            r#"{"op":"verify_recovery_card","payload":"test","passphrase":null}"#
        )
        .is_err()
    );

    let user_path = temp.path().join("user-chosen-backup.miocube");
    let passphrase = "Stage 0B backup fixture phrase";
    let request = UserControlRequest::PrepareEncryptedBackup {
        passphrase: passphrase.to_owned().into(),
    };
    assert!(!format!("{request:?}").contains(passphrase));
    let wire = serde_json::to_value(&request)?;
    assert_eq!(wire.as_object().unwrap().len(), 2);
    assert_eq!(wire["op"], "prepare_encrypted_backup");
    assert!(!wire.to_string().contains(user_path.to_str().unwrap()));
    let response = control.call(request.clone()).await?;
    assert!(serde_json::to_vec(&response).is_err());
    let UserControlResponse::EncryptedBackup { envelope } = response else {
        panic!("expected encrypted backup bytes, got {response:?}");
    };
    assert!(
        !user_path.exists(),
        "Session 0 must not write the chosen path"
    );
    assert!(envelope.len() > crate::local_frame::MAX_FRAME_BYTES);
    assert!(!envelope.contains(passphrase));
    admin.store(false, Ordering::Release);
    assert!(matches!(
        control.call(request).await?,
        UserControlResponse::CodedError { code, .. } if code == "permission_denied"
    ));
    admin.store(true, Ordering::Release);
    let encrypted_fixture = envelope.clone();
    host_features::save_host_backup(user_path.clone(), envelope, passphrase.to_owned().into())
        .await?;
    assert_eq!(std::fs::read(&user_path)?, encrypted_fixture.as_bytes());

    let UserControlResponse::UiSnapshot { snapshot } =
        control.call(UserControlRequest::GetUiSnapshot).await?
    else {
        panic!("expected the redacted snapshot");
    };
    let encoded = serde_json::to_string(&snapshot)?;
    assert!(!encoded.contains(card.as_str()));
    assert!(!encoded.contains(invitation_text.as_str()));
    assert!(!encoded.contains(passphrase));
    assert!(!encoded.contains(user_path.to_str().unwrap()));
    assert_eq!(snapshot.runtime.run_id, Some(run_id));
    let UserControlResponse::Precodes { page } = control.call(inventory(run_id)).await? else {
        panic!("missing revoked inventory");
    };
    assert_ne!(page.revision, revision);
    assert_eq!(page.entries[0].state, PrecodeState::Revoked);

    control.disconnect();
    shutdown.cancel();
    conn1.await?;
    host.shutdown().await;

    let saved = crate::node_backup::NodeBackup::import_encrypted(&encrypted_fixture, passphrase)?;
    assert_eq!(saved.node.identity(), identity);
    assert_eq!(saved.node.history.records.len(), originals.len());
    for ((header, body), original) in saved.node.history.records.iter().zip(&originals) {
        assert_eq!(header, &original.header);
        assert!(body == &original.body);
    }
    #[cfg(unix)]
    {
        use crate::{
            local_api::{archive, connect_and_call},
            unix_local_api::{UnixDaemonConfig, run_unix_daemon, wait_for_socket},
        };
        use miocube_types::host_ipc::{LocalApiRequest as Request, LocalApiResponse as Response};

        let config = UnixDaemonConfig {
            data_dir: temp.path().join("target"),
            socket_path: temp.path().join("run/api.sock"),
            operator_uid: None,
        };
        let stop = CancellationToken::new();
        let daemon = tokio::spawn(run_unix_daemon(config.clone(), stop.clone()));
        // Even a valid, complete envelope without the end frame must not
        // trigger an import. Half-close so an erroneous receipt is observable.
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut interrupted = wait_for_socket(&config.socket_path).await;
        let length = encrypted_fixture.len() as u64;
        let request = Request::OpenArchive {
            operation: miocube_types::host_ipc::ArchiveOperation::Import { length },
            passphrase: passphrase.to_owned().into(),
        };
        assert!(matches!(
            connect_and_call(&mut interrupted, request).await?,
            Response::ArchiveReady { length: accepted } if accepted == length
        ));
        for data in
            archive::chunks(encrypted_fixture.as_bytes()).take_while(|chunk| !chunk.is_empty())
        {
            archive::write_chunk(&mut interrupted, data).await?;
        }
        interrupted.shutdown().await?;
        let mut reply = Vec::new();
        interrupted.read_to_end(&mut reply).await?;
        assert!(reply.is_empty());
        assert!(!config.data_dir.join("node").exists());
        let mut caller = wait_for_socket(&config.socket_path).await;
        let result = archive::upload(
            &mut caller,
            encrypted_fixture.as_bytes(),
            passphrase.to_owned().into(),
        )
        .await?;
        assert!(matches!(result, Response::Ok), "{result:?}");
        let Response::Status { snapshot } = connect_and_call(&mut caller, Request::Status).await?
        else {
            panic!("missing imported identity");
        };
        assert_eq!(
            snapshot.node_id,
            Some(NodeId::from_bytes(*identity.as_bytes()))
        );
        drop(caller);
        stop.cancel();
        daemon.await?.unwrap();
        let restored =
            crate::native_network::NativeNetwork::open(config.data_dir.join("node")).await?;
        assert_eq!(restored.status().node_id, identity);
        assert!(restored.store.applied_records().await? == originals);
        restored.close().await;
    }
    Ok(())
}

#[tokio::test]
async fn conn3_receive_stays_live_through_repeated_provider_off_and_popup_refresh()
-> Result<(), ClientError> {
    use super::collab_proto::NotificationFrame;
    use crate::{
        native_pairing::test_delivery::issuer,
        service_policy::{Service, ServiceRule, now},
    };
    use miocube_types::notifications::{
        NotificationCapabilityState as Capability, NotificationCounter, NotificationDirection,
        NotificationHostCommand, NotificationHostEvent, NotificationPostDto,
        NotificationPreferencesDto, NotificationPreviewPolicy, NotificationSourceKind,
    };

    let tmp = tempfile::tempdir()?;
    let source = issuer(&tmp.path().join("source")).await?;
    source.notifications().set_capabilities(
        Capability::Ready,
        Capability::Ready,
        Capability::Unsupported,
    );
    let source_bridge = source.notifications().attach_bridge();
    source.enable_notifications().await?;
    let invite = source.issue_precode(now() + 300, Some(1)).await?;
    let data = tmp.path().join("service");
    let sink = Arc::new(
        NativeClient::join_with_resources(
            data.join("node"),
            &invite,
            std::net::Ipv4Addr::LOCALHOST,
            crate::resources::ResourceConfig {
                replacement: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await?,
    );
    assert_eq!(
        sink.request_admission(&invite).await?,
        crate::manual_admission::AdmissionStage::Complete
    );
    let prev_notif_rev = source
        .service_rule_status(Service::Notifications)
        .await?
        .revision;
    source
        .set_service_rule(
            source.status().await.node.node_id,
            Service::Notifications,
            prev_notif_rev,
            ServiceRule {
                allowed: [sink.status().await.node.node_id].into_iter().collect(),
                ..Default::default()
            },
        )
        .await?;

    let shutdown = CancellationToken::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(None, Some(data))?,
        new_test_agent_hub(),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let host = Arc::clone(hub.service_node_host().unwrap());
    host.set_external_client(Some(sink.clone())).await;
    let (control, conn) = hub
        .connect_control_duplex(4053, 1, shutdown.clone())
        .await?;
    let (collab, session, mut inbox) =
        attach_notification_companion(hub, 4053, shutdown.clone()).await;
    let lane = collab.conn().notification_lane().unwrap();

    let preference = |user_session, peer, direction| NotificationHostEvent::Preferences {
        user_session,
        peer,
        direction,
        preferences: NotificationPreferencesDto {
            enabled: true,
            preview: NotificationPreviewPolicy::Always,
            ..Default::default()
        },
    };
    source_bridge
        .events
        .send(preference(
            source_bridge.user_session,
            NodeId::from_bytes(*sink.address().id.as_bytes()),
            NotificationDirection::Provide,
        ))
        .await
        .unwrap();
    assert!(lane.send(NotificationFrame::Event(preference(
        session,
        NodeId::from_bytes(*source.address().id.as_bytes()),
        NotificationDirection::Receive,
    ))));
    sink.sync_services(source.address()).await?;
    let wait = Duration::from_secs(10);
    tokio::time::timeout(wait, async {
        while sink.notification_status().active_subscriptions != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let generation = lane.generation();

    for lifetime in 1..=2 {
        if lifetime == 2 {
            for _ in 0..2 {
                assert!(matches!(
                    control
                        .call(UserControlRequest::SetLocalServiceEnabled {
                            service: AclService::Notifications,
                            enabled: false,
                        })
                        .await?,
                    UserControlResponse::Ok
                ));
            }
            assert!(lane.send(NotificationFrame::Capabilities {
                capture: Capability::Unsupported,
                popup: Capability::Ready,
            }));
            tokio::time::timeout(wait, async {
                while sink.notification_status().popup != Capability::Ready {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
        }
        source_bridge
            .events
            .send(NotificationHostEvent::Post {
                user_session: source_bridge.user_session,
                post: NotificationPostDto {
                    lifetime: NotificationCounter(lifetime),
                    revision: NotificationCounter(1),
                    app_id: "org.example.chat".into(),
                    app_name: "Chat".into(),
                    title: Some(format!("Notification {lifetime}")),
                    preview: None,
                    source: NotificationSourceKind::Ordinary,
                    ongoing: false,
                    foreground_service: false,
                    clearable: true,
                    private_or_hidden: false,
                    sensitive: false,
                    single_remote_input: false,
                },
            })
            .await
            .unwrap();
        let Some((
            actual_generation,
            _,
            NotificationFrame::Command(NotificationHostCommand::Show {
                user_session,
                popup,
                item,
                ..
            }),
        )) = tokio::time::timeout(wait, inbox.recv()).await?
        else {
            panic!("expected a new live card without reattaching");
        };
        assert_eq!((actual_generation, user_session), (generation, session));
        assert_eq!(
            item.card.title.as_deref(),
            Some(format!("Notification {lifetime}").as_str())
        );
        assert_eq!(popup, lifetime == 2);
    }

    collab.close("test complete").await;
    control.disconnect();
    shutdown.cancel();
    conn.await??;
    host.shutdown().await;
    source.close().await?;
    Ok(())
}

async fn attach_notification_companion(
    hub: Arc<UserBridgeHub>,
    pid: u32,
    shutdown: CancellationToken,
) -> (
    super::collab_bridge::CollabClient,
    miocube_types::notifications::NotificationCounter,
    super::collab_bridge::NotificationInbox,
) {
    use super::{
        collab_bridge::CollabClient,
        collab_proto::{CAP_NOTIFICATIONS_V1, NotificationFrame},
    };
    use miocube_types::notifications::{
        NotificationCapabilityState as Capability, NotificationHostEvent,
    };
    let (server, pipe) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        hub.serve_connection(
            server,
            ValidatedPipeClient { pid, session_id: 1 },
            shutdown,
            CancellationToken::new(),
            || Some(1),
        )
        .await
    });
    let (client, _inbox) = CollabClient::connect_stream(
        pipe,
        pid,
        1,
        vec![CAP_NOTIFICATIONS_V1.into()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let lane = client.conn().notification_lane().unwrap();
    let mut rx = lane.take_receiver().unwrap();
    let user_session = tokio::time::timeout(Duration::from_secs(2), async {
        assert!(matches!(
            rx.recv().await,
            Some((_, _, NotificationFrame::Configure { enabled: false }))
        ));
        assert!(lane.send(NotificationFrame::Capabilities {
            capture: Capability::Unsupported,
            popup: Capability::Unsupported
        }));
        let Some((_, _, NotificationFrame::Start { user_session })) = rx.recv().await else {
            panic!("missing notification session")
        };
        let capabilities = || NotificationFrame::Capabilities {
            capture: Capability::Unsupported,
            popup: Capability::Unsupported,
        };
        assert!(
            lane.send(NotificationFrame::Event(NotificationHostEvent::Lost {
                user_session
            }))
        );
        assert!(lane.send(capabilities()));
        let Some((
            _,
            _,
            NotificationFrame::Start {
                user_session: fresh,
            },
        )) = rx.recv().await
        else {
            panic!("unlock did not grant a new session")
        };
        assert_ne!(fresh, user_session);
        assert!(
            lane.send(NotificationFrame::Event(NotificationHostEvent::Lost {
                user_session
            }))
        );
        assert!(
            lane.send(NotificationFrame::Event(NotificationHostEvent::Ready {
                user_session: fresh
            }))
        );
        fresh
    })
    .await
    .unwrap();
    (client, user_session, rx)
}

#[test]
fn removed_node_marker_whitelist_protects_service_config_and_user_files() {
    assert!(crate::local_api::is_node_marker_name("node.key"));
    assert!(crate::local_api::is_node_marker_name("management.sqlite"));
    assert!(crate::local_api::is_node_marker_name(
        "management.sqlite-wal"
    ));
    assert!(crate::local_api::is_node_marker_name("services.records"));
    assert!(crate::local_api::is_node_marker_name("migration.tmp"));
    assert!(!crate::local_api::is_node_marker_name(
        "service-config.json"
    ));
    assert!(!crate::local_api::is_node_marker_name("file-staging"));
    assert!(!crate::local_api::is_node_marker_name("received"));
    assert!(!crate::local_api::is_node_marker_name("logs"));
    assert!(!crate::local_api::is_node_marker_name("wintun-owner"));
}

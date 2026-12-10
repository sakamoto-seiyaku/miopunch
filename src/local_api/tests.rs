use std::sync::atomic::AtomicUsize;

use tokio::{
    io::{DuplexStream, duplex},
    task::JoinHandle,
};
use zeroize::{Zeroize, Zeroizing};

use super::*;

fn context(tier: LocalApiAccessTier) -> LocalApiConnectionContext {
    LocalApiConnectionContext {
        tier,
        caller_id: "local-test-caller".to_owned(),
        transport_label: "duplex".to_owned(),
    }
}

fn connect(
    server: Arc<LocalApiServer>,
    authenticate: impl FnMut(&DuplexStream) -> Result<LocalApiConnectionContext, IpcError>
    + Send
    + 'static,
) -> (DuplexStream, JoinHandle<Result<(), IpcError>>) {
    let (client, pipe) = duplex(128 * 1024);
    let task = tokio::spawn(async move {
        server
            .serve_stream(pipe, authenticate, CancellationToken::new())
            .await
    });
    (client, task)
}

async fn finish(task: JoinHandle<Result<(), IpcError>>) {
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[derive(Default)]
struct RecordingHost {
    calls: Mutex<Vec<&'static str>>,
    down: AtomicBool,
}

impl LocalApiHostHooks for RecordingHost {
    fn node(&self) -> LocalApiHostNode {
        LocalApiHostNode::Inactive(if self.down.load(Ordering::Relaxed) {
            Stage::Down
        } else {
            Stage::Unconfigured
        })
    }

    fn lifecycle(self: Arc<Self>, request: &LocalApiRequest) -> LocalApiHostFuture<'_> {
        Box::pin(async move {
            let call = match request {
                Request::Init { .. } => "init",
                Request::PairStart { .. } => "pair",
                Request::AcknowledgeRecoverySaved => "acknowledge",
                Request::Join { .. } => "join",
                Request::Up => {
                    self.down.store(false, Ordering::Relaxed);
                    "up"
                }
                Request::Down => {
                    self.down.store(true, Ordering::Relaxed);
                    "down"
                }
                Request::LeaveNetwork { confirm: true } => "leave",
                _ => panic!("unexpected lifecycle request: {request:?}"),
            };
            self.calls.lock().unwrap().push(call);
            Response::Ok
        })
    }

    fn set_service(
        &self,
        service: crate::service_policy::Service,
        enabled: bool,
    ) -> LocalApiHostFuture<'_> {
        Box::pin(async move {
            assert_eq!(service, crate::service_policy::Service::Clipboard);
            assert!(enabled);
            self.calls.lock().unwrap().push("clipboard");
            Response::Ok
        })
    }

    fn files<'a>(&'a self, operation: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a> {
        Box::pin(async move {
            assert!(matches!(
                operation,
                LocalApiFileOperation::Approve("incoming")
            ));
            self.calls.lock().unwrap().push("approve");
            error(Code::NoInteractiveCompanion, "companion detached").into()
        })
    }
}

#[tokio::test]
async fn hosted_requests_delegate_after_authorization_and_use_the_live_host_stage() {
    let profile = tempfile::tempdir().unwrap();
    let host = Arc::new(RecordingHost::default());
    let server = Arc::new(
        LocalApiServer::new_unconfigured(
            profile.path().to_owned(),
            LocalApiHostMode::WindowsService,
            None,
            LeaseRegistry::new(),
        )
        .with_host_hooks(host.clone()),
    );
    let clipboard = || Request::AclSetService {
        service: "clipboard".to_owned(),
        enabled: true,
    };
    assert!(matches!(
        server.handle_request(&context(ReadOnly), clipboard()).await,
        Response::Error {
            code: Code::PermissionDenied,
            ..
        }
    ));
    for request in [
        Request::PairStart { alias: None },
        Request::AcknowledgeRecoverySaved,
    ] {
        assert!(matches!(
            server.handle_request(&context(Operator), request).await,
            Response::Error {
                code: Code::PermissionDenied,
                ..
            },
        ));
    }
    assert!(host.calls.lock().unwrap().is_empty());

    let (mut client, task) = connect(server.clone(), |_| Ok(context(Admin)));
    for request in [
        clipboard(),
        Request::Init { alias: None },
        Request::PairStart { alias: None },
        Request::AcknowledgeRecoverySaved,
        Request::Join {
            credential: "handled by the host".to_owned().into(),
            precode: false,
            alias: None,
        },
        Request::LeaveNetwork { confirm: true },
        Request::Down,
    ] {
        assert!(matches!(
            connect_and_call(&mut client, request).await.unwrap(),
            Response::Ok
        ));
    }
    status(&mut client, Stage::Down).await;
    assert!(matches!(
        connect_and_call(&mut client, Request::Up).await.unwrap(),
        Response::Ok
    ));
    status(&mut client, Stage::Unconfigured).await;

    assert!(matches!(
        connect_and_call(
            &mut client,
            Request::FileApprove {
                task_id: "incoming".to_owned()
            }
        )
        .await
        .unwrap(),
        Response::Error {
            code: Code::NoInteractiveCompanion,
            ..
        }
    ));
    drop(client);
    finish(task).await;
    server.shutdown().await;
    assert_eq!(
        host.calls.lock().unwrap().as_slice(),
        &[
            "clipboard",
            "init",
            "pair",
            "acknowledge",
            "join",
            "leave",
            "down",
            "up",
            "approve"
        ],
    );
    assert!(!profile.path().join("node").exists());
}

#[tokio::test]
async fn per_request_authentication_and_privilege_boundaries() {
    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::new_unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    const READS: &[&str] = &[
        r#"{"op":"ping","seq":7}"#,
        r#"{"op":"status"}"#,
        r#"{"op":"peers"}"#,
        r#"{"op":"peer_ping","peer":"a","count":1}"#,
        r#"{"op":"links","throughput":false}"#,
        r#"{"op":"list_requests"}"#,
        r#"{"op":"acl_get"}"#,
        r#"{"op":"serve_list"}"#,
        r#"{"op":"forward_list"}"#,
        r#"{"op":"files_list"}"#,
        r#"{"op":"export_redacted_log"}"#,
    ];
    const OPERATIONS: &[&str] = &[
        r#"{"op":"up"}"#,
        r#"{"op":"down"}"#,
        r#"{"op":"pair_cancel"}"#,
        r#"{"op":"set_config","alias":"desk","clear_operator":false}"#,
        r#"{"op":"invite_one_time"}"#,
        r#"{"op":"invite_precode","max_uses":1,"ttl_secs":60}"#,
        r#"{"op":"invite_guest","services":["files"],"ttl_secs":60}"#,
        r#"{"op":"approve_request","request_id":"x"}"#,
        r#"{"op":"reject_request","request_id":"x"}"#,
        r#"{"op":"acl_set_service","service":"files","enabled":true}"#,
        r#"{"op":"acl_set_peer_rule","peer":"p","service":"files","allowed":true}"#,
        r#"{"op":"serve_add","target":"127.0.0.1:8080","allowed_peers":[]}"#,
        r#"{"op":"serve_remove","target":"127.0.0.1:8080"}"#,
        r#"{"op":"forward_add_bg","peer":"p","bind_addr":"127.0.0.1:0","target":"127.0.0.1:80","protocol":"tcp"}"#,
        r#"{"op":"forward_remove","id":"x"}"#,
        r#"{"op":"file_approve","task_id":"x"}"#,
        r#"{"op":"file_reject","task_id":"x"}"#,
        r#"{"op":"file_cancel","task_id":"x"}"#,
        r#"{"op":"file_resume","task_id":"x"}"#,
        r#"{"op":"stream_resize","stream_id":1,"cols":80,"rows":24}"#,
        r#"{"op":"stream_close","stream_id":1}"#,
    ];
    const ADMINISTRATION: &[&str] = &[
        r#"{"op":"acknowledge_recovery_saved"}"#,
        r#"{"op":"pair_start","alias":""}"#,
        r#"{"op":"set_config","clear_operator":true}"#,
        r#"{"op":"join","credential":"not an invitation","precode":false}"#,
        r#"{"op":"backup_export","passphrase":"redacted"}"#,
        r#"{"op":"backup_import","bytes_b64":"no","passphrase":""}"#,
        r#"{"op":"recovery_card_export","passphrase":"redacted"}"#,
        r#"{"op":"recovery_card_export_paper","confirm_plaintext_paper":false}"#,
        r#"{"op":"recovery_card_verify","card_text":"test"}"#,
        r#"{"op":"leave_network","confirm":false}"#,
        r#"{"op":"reapply_after_removal"}"#,
        r#"{"op":"admin_action","action":{"kind":"custody_status"}}"#,
        r#"{"op":"links","peer":"a","throughput":true}"#,
    ];
    let tier = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let (mut client, task) = connect(server, {
        let tier = tier.clone();
        let calls = calls.clone();
        move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(context(
                [ReadOnly, Operator, Admin][tier.load(Ordering::Relaxed)],
            ))
        }
    });
    let groups = [READS, OPERATIONS, ADMINISTRATION];
    for current in 0..3 {
        tier.store(current, Ordering::Relaxed);
        for (required, group) in groups.iter().enumerate() {
            for request in *group {
                let request = serde_json::from_str(request).unwrap();
                let response = connect_and_call(&mut client, request).await.unwrap();
                assert_eq!(
                    matches!(
                        response,
                        Response::Error {
                            code: Code::PermissionDenied,
                            ..
                        }
                    ),
                    current < required,
                    "{response:?}",
                );
            }
        }
    }
    assert_eq!(
        calls.load(Ordering::Relaxed),
        3 * groups.iter().map(|g| g.len()).sum::<usize>()
    );
    drop(client);
    finish(task).await;
}

#[tokio::test]
async fn request_payload_cannot_elevate_identity_or_open_a_stream() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::new_unconfigured(
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut client, task) = connect(server.clone(), |_| Ok(context(ReadOnly)));
    let forged = serde_json::json!({
        "request_id": 11,
        "caller_id": "administrator",
        "tier": "admin",
        "request": { "op": "init", "alias": "must not be created" }
    });
    write_json_frame_with_timeout(&mut client, &forged, WRITE_TIMEOUT)
        .await
        .unwrap();
    let (_, payload) = FrameReader::new()
        .read_zeroizing_frame_with_limit(&mut client, MAX_FRAME_BYTES)
        .await
        .unwrap();
    assert!(matches!(
        serde_json::from_slice::<LocalApiServerMessage>(&payload).unwrap(),
        LocalApiServerMessage::Response {
            request_id: 11,
            result: Response::Error {
                code: Code::PermissionDenied,
                ..
            }
        }
    ));
    assert!(!dir.path().join("node").exists());
    drop(client);
    finish(task).await;

    let specs = [
        LocalApiStreamSpec::Terminal {
            peer: "peer".to_owned(),
            workspace: None,
            command: None,
            cols: 80,
            rows: 24,
        },
        LocalApiStreamSpec::ForwardForeground {
            peer: "peer".to_owned(),
            bind_addr: "127.0.0.1:0".to_owned(),
            target: "127.0.0.1:8080".to_owned(),
            protocol: "tcp".to_owned(),
        },
        LocalApiStreamSpec::FileSend {
            peer: "peer".to_owned(),
            relative_name: "test".to_owned(),
            total_bytes: 0,
            sha256_hex: "0".repeat(64),
        },
        LocalApiStreamSpec::FileRecv {
            task_id: "0".repeat(32),
        },
    ];
    for tier in [ReadOnly, Operator, Admin] {
        for spec in &specs {
            let (mut client, task) = connect(server.clone(), move |_| Ok(context(tier)));
            let response = connect_and_call(
                &mut client,
                Request::OpenStream {
                    stream: spec.clone(),
                },
            )
            .await
            .unwrap();
            let expected = if tier == ReadOnly {
                Code::PermissionDenied
            } else {
                Code::Unconfigured
            };
            assert!(matches!(response, Response::Error { code, .. } if code == expected));
            drop(client);
            finish(task).await;
        }
    }
}

async fn status(pipe: &mut DuplexStream, expected: Stage) -> LocalApiStatusDto {
    let Response::Status { snapshot } = connect_and_call(pipe, Request::Status).await.unwrap()
    else {
        panic!("expected status")
    };
    assert_eq!(snapshot.stage, expected);
    snapshot
}

#[tokio::test]
async fn cold_start_down_up_and_operator_persistence() {
    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::new_unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut client, task) = connect(server.clone(), |_| Ok(context(Admin)));
    assert!(
        status(&mut client, Stage::Unconfigured)
            .await
            .node_id
            .is_none()
    );
    assert!(matches!(
        connect_and_call(
            &mut client,
            Request::Init {
                alias: Some("Living room".to_owned()),
            }
        )
        .await
        .unwrap(),
        Response::Ok
    ));
    let running = status(&mut client, Stage::Running).await;
    assert_eq!(running.alias.as_deref(), Some("Living room"));
    let rejected = connect_and_call(
        &mut client,
        Request::RecoveryCardExportPaper {
            confirm_plaintext_paper: false,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        rejected,
        Response::Error {
            code: Code::ConfirmationRequired,
            ..
        }
    ));
    let Response::RecoveryCard { card_text } = connect_and_call(
        &mut client,
        Request::RecoveryCardExportPaper {
            confirm_plaintext_paper: true,
        },
    )
    .await
    .unwrap() else {
        panic!("expected explicitly confirmed paper recovery card")
    };
    let verified = connect_and_call(
        &mut client,
        Request::RecoveryCardVerify {
            card_text: card_text.to_string(),
            passphrase: None,
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(verified, Response::RecoveryCardVerified { network_id } if Some(network_id) == running.network_id)
    );

    assert!(
        status(&mut client, Stage::Running)
            .await
            .pending_actions
            .contains(&LocalApiPendingAction::RecoveryCardExport)
    );
    assert!(matches!(
        connect_and_call(&mut client, Request::AcknowledgeRecoverySaved)
            .await
            .unwrap(),
        Response::Ok
    ));
    assert!(
        !status(&mut client, Stage::Running)
            .await
            .pending_actions
            .contains(&LocalApiPendingAction::RecoveryCardExport)
    );

    assert!(profile.path().join("node/node.key").is_file());
    assert!(matches!(
        connect_and_call(&mut client, Request::Down).await.unwrap(),
        Response::Ok
    ));
    assert_eq!(
        status(&mut client, Stage::Down).await.node_id,
        running.node_id
    );
    assert!(matches!(
        connect_and_call(&mut client, Request::Up).await.unwrap(),
        Response::Ok
    ));
    assert_eq!(
        status(&mut client, Stage::Running).await.network_id,
        running.network_id
    );

    let operator = if cfg!(windows) {
        "S-1-5-21-1-2-3-1001"
    } else {
        "1001"
    };
    assert!(matches!(
        connect_and_call(
            &mut client,
            Request::SetConfig {
                alias: None,
                operator: Some(operator.to_owned()),
                clear_operator: false,
            }
        )
        .await
        .unwrap(),
        Response::Ok
    ));
    assert_eq!(
        LocalApiServer::load_operator(profile.path()).unwrap(),
        Some(Some(operator.to_owned()))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            profile
                .path()
                .join(OPERATOR_SETTINGS)
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(matches!(
        connect_and_call(
            &mut client,
            Request::SetConfig {
                alias: None,
                operator: None,
                clear_operator: true,
            }
        )
        .await
        .unwrap(),
        Response::Ok
    ));
    assert_eq!(
        LocalApiServer::load_operator(profile.path()).unwrap(),
        Some(None)
    );
    drop(client);
    finish(task).await;
    server.shutdown().await;
}

fn peer(byte: u8, alias: &str) -> LocalApiPeerDto {
    LocalApiPeerDto {
        node_id: NodeId::from_bytes([byte; 32]),
        alias: Some(alias.to_owned()),
        role: MemberRoleDto::Member,
        online: false,
        active_services: vec![],
    }
}

#[test]
fn ambiguous_peer_lists_full_ids_and_exact_id_has_priority() {
    let peers = [peer(0xa0, "Desk A"), peer(0xa1, "Desk B")];
    let exact = peers[0].node_id.to_string();
    assert_eq!(
        commands::resolve_peer(&peers, &exact).unwrap(),
        peers[0].node_id
    );
    assert_eq!(
        commands::resolve_peer(&peers, "a1").unwrap(),
        peers[1].node_id
    );
    assert_eq!(
        commands::resolve_peer(&peers, "desk a").unwrap(),
        peers[0].node_id
    );
    for selector in ["a", "desk"] {
        let Failure(code, message) = commands::resolve_peer(&peers, selector).unwrap_err();
        assert_eq!(code, Code::AmbiguousPeer);
        for peer in &peers {
            assert!(message.contains(&peer.node_id.to_string()));
        }
    }
}

#[test]
fn short_peer_id_and_alias_prefixes_are_unioned_and_deduplicated() {
    let a = peer(0xa1, "A1 first");
    let b = peer(0xb0, "A1 other");
    assert_eq!(
        commands::resolve_peer(std::slice::from_ref(&a), "a1").unwrap(),
        a.node_id
    );
    let peers = [a, b];
    assert!(matches!(
        commands::resolve_peer(&peers, "a1"),
        Err(Failure(Code::AmbiguousPeer, _))
    ));
    let exact = peers[0].node_id.to_string();
    let mut peers = peers;
    peers[1].alias = Some(exact.clone());
    assert_eq!(
        commands::resolve_peer(&peers, &exact).unwrap(),
        peers[0].node_id
    );
}

async fn native_fixture(profile: &Path) -> (Arc<NativeClient>, NodeId) {
    use crate::{daily_management::ManagementAction, native_network::NativeNetwork};
    let dir = profile.join("node");
    let mut node = NativeNetwork::create(&dir).await.unwrap();
    let peer = p2panda_core::SigningKey::generate().verifying_key();
    let mut session = node.begin_management_session();
    node.manage(&mut session, ManagementAction::AddMember(peer))
        .await
        .unwrap();
    node.close().await;
    let client = NativeClient::open(&dir, BIND).await.unwrap();
    let card = client
        .render_recovery_paper(crate::recovery_card::PlaintextPaperConfirmation::Confirmed)
        .await
        .unwrap();
    crate::native_files::write_private(&profile.join("fixture-card"), card.as_bytes()).unwrap();
    client.mark_recovery_exported().await.unwrap();
    client.acknowledge_recovery_saved().await.unwrap();
    (Arc::new(client), NodeId::from_bytes(*peer.as_bytes()))
}

#[tokio::test]
async fn serve_remote_target_lifecycle_and_diagnostics_over_duplex() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let server = Arc::new(LocalApiServer::new_with_client(
        native,
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    assert!(matches!(
        connect_and_call(&mut pipe, Request::Ping { seq: 42 })
            .await
            .unwrap(),
        Response::Pong { seq: 42 }
    ));
    let Response::Netcheck { report } = connect_and_call(&mut pipe, Request::Netcheck)
        .await
        .unwrap()
    else {
        panic!("expected netcheck")
    };
    assert!(report.diagnostics_redacted);
    let target = "127.0.0.1:8080".to_owned();
    assert!(matches!(
        connect_and_call(
            &mut pipe,
            Request::ServeAdd {
                target: target.clone(),
                label: Some("demo".to_owned()),
                allowed_peers: vec![peer.to_string()],
            }
        )
        .await
        .unwrap(),
        Response::Ok
    ));
    let Response::Serve { entries } = connect_and_call(&mut pipe, Request::ServeList)
        .await
        .unwrap()
    else {
        panic!("expected serve entries")
    };
    assert_eq!(
        entries,
        vec![LocalApiServeEntryDto {
            target: target.clone(),
            label: Some("demo".to_owned()),
            allowed_peers: vec![peer],
        }]
    );
    assert!(matches!(
        connect_and_call(&mut pipe, Request::ServeRemove { target })
            .await
            .unwrap(),
        Response::Ok
    ));
    assert!(
        matches!(connect_and_call(&mut pipe, Request::ServeList).await.unwrap(), Response::Serve { entries } if entries.is_empty())
    );
    drop(pipe);
    finish(task).await;
    server.shutdown().await;
}

#[tokio::test]
async fn foreground_listener_and_lease_end_when_the_cli_drops() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let leases = LeaseRegistry::new();
    let server = Arc::new(LocalApiServer::new_with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        leases.clone(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    let opened = connect_and_call(
        &mut pipe,
        Request::OpenStream {
            stream: LocalApiStreamSpec::ForwardForeground {
                peer: peer.to_string(),
                bind_addr: "127.0.0.1:0".to_owned(),
                target: "127.0.0.1:8080".to_owned(),
                protocol: "tcp".to_owned(),
            },
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(opened, Response::StreamOpened { .. }),
        "{opened:?}"
    );
    let status = native.forwarding_status();
    let address: std::net::SocketAddr = status["listeners"][0]["listen"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(leases.total_lease_count(), 1);
    assert!(tokio::net::TcpListener::bind(address).await.is_err());
    drop(pipe);
    finish(task).await;
    assert_eq!(leases.total_lease_count(), 0);
    assert!(
        native.forwarding_status()["listeners"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(tokio::net::TcpListener::bind(address).await.is_ok());
    server.shutdown().await;
}

#[tokio::test]
async fn secret_frames_wipe_and_rejected_credentials_do_not_enter_diagnostics() {
    const SECRET: &str = "never print this passphrase";
    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::new_unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, task) = connect(server, |_| Ok(context(Admin)));
    let request = Request::RecoveryCardVerify {
        card_text: "unparseable".to_owned(),
        passphrase: Some(SECRET.to_owned().into()),
    };
    assert!(!format!("{request:?}").contains(SECRET));
    assert!(!format!("{:?}", RecoveryPassphrase::from(SECRET.to_owned())).contains(SECRET));
    let (mut wire, mut frame) = duplex(4096);
    let envelope = LocalApiEnvelope {
        request_id: 1,
        request: request.clone(),
    };
    write_json_frame_with_timeout(&mut wire, &envelope, WRITE_TIMEOUT)
        .await
        .unwrap();
    let (_, mut payload): (_, Zeroizing<Vec<u8>>) = FrameReader::new()
        .read_zeroizing_frame_with_limit(&mut frame, MAX_FRAME_BYTES)
        .await
        .unwrap();
    assert!(
        payload
            .windows(SECRET.len())
            .any(|bytes| bytes == SECRET.as_bytes())
    );
    payload.as_mut_slice().zeroize();
    assert!(payload.iter().all(|&byte| byte == 0));

    let failure = connect_and_call(&mut pipe, request).await.unwrap();
    assert!(matches!(
        failure,
        Response::Error {
            code: Code::InvalidArgument,
            ..
        }
    ));
    assert!(!format!("{failure:?}").contains(SECRET));
    let Response::RedactedLog { text } =
        connect_and_call(&mut pipe, Request::ExportRedactedLog { max_bytes: None })
            .await
            .unwrap()
    else {
        panic!("expected safe diagnostics")
    };
    assert!(text.contains("RecoveryCardVerify InvalidArgument"));
    assert!(!text.contains(SECRET));
    drop(pipe);
    finish(task).await;
}

async fn stream_closed(pipe: &mut DuplexStream, expected_id: u64) -> (Option<Code>, Option<i32>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut reader = FrameReader::new();
        loop {
            let (kind, body) = reader.read_raw_frame(pipe).await.unwrap();
            assert_eq!(kind, FrameKind::ControlJson);
            match serde_json::from_slice(&body).unwrap() {
                LocalApiServerMessage::Event {
                    event:
                        LocalApiEvent::StreamClosed {
                            stream_id,
                            error,
                            exit_code,
                        },
                } => {
                    assert_eq!(stream_id, expected_id);
                    return (error, exit_code);
                }
                LocalApiServerMessage::Event {
                    event: LocalApiEvent::Progress { .. },
                } => {}
                other => panic!("unexpected stream message: {other:?}"),
            }
        }
    })
    .await
    .expect("stream did not close")
}

#[tokio::test]
async fn closing_a_forward_listener_closes_the_foreground_ipc_stream() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let leases = LeaseRegistry::new();
    let server = Arc::new(LocalApiServer::new_with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        leases.clone(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    let opened = connect_and_call(
        &mut pipe,
        Request::OpenStream {
            stream: LocalApiStreamSpec::ForwardForeground {
                peer: peer.to_string(),
                bind_addr: "127.0.0.1:0".into(),
                target: "127.0.0.1:80".into(),
                protocol: "tcp".into(),
            },
        },
    )
    .await
    .unwrap();
    let Response::StreamOpened {
        stream_id,
        receipt: None,
    } = opened
    else {
        panic!("forward did not open: {opened:?}");
    };
    let status = native.forwarding_status();
    let id = status["listeners"][0]["id"].as_str().unwrap().to_owned();
    assert!(matches!(
        server
            .handle_request(&context(Operator), Request::ForwardRemove { id })
            .await,
        Response::Ok
    ));
    assert_eq!(stream_closed(&mut pipe, stream_id).await, (None, None));
    finish(task).await;
    assert_eq!(leases.total_lease_count(), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn failed_background_forward_reply_rolls_back_the_listener() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let server = Arc::new(LocalApiServer::new_with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    let request = Request::ForwardAddBg {
        peer: peer.to_string(),
        bind_addr: "127.0.0.1:0".into(),
        target: "127.0.0.1:80".into(),
        protocol: "tcp".into(),
    };
    // A successful delivery commits the listener; a broken response does not.
    let response = connect_and_call(&mut pipe, request.clone()).await.unwrap();
    let Response::ForwardAdded { entry } = response else {
        panic!("forward did not open: {response:?}")
    };
    assert!(matches!(
        server
            .handle_request(&context(Operator), Request::ForwardRemove { id: entry.id })
            .await,
        Response::Ok
    ));
    write_json_frame_with_timeout(
        &mut pipe,
        &LocalApiEnvelope {
            request_id: 2,
            request,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    drop(pipe);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        native.forwarding_status()["listeners"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    server.shutdown().await;
}

struct FileHost {
    live: Active,
    expected_peer: NodeId,
    uploaded: Mutex<Vec<Vec<u8>>>,
    download: Vec<u8>,
}

impl LocalApiHostHooks for FileHost {
    fn node(&self) -> LocalApiHostNode {
        LocalApiHostNode::Running(self.live.clone())
    }

    fn lifecycle(self: Arc<Self>, _: &Request) -> LocalApiHostFuture<'_> {
        unreachable!("the fixture only exposes file streams")
    }

    fn set_service(&self, _: crate::service_policy::Service, _: bool) -> LocalApiHostFuture<'_> {
        unreachable!("the fixture only exposes file streams")
    }

    fn files<'a>(&'a self, _: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a> {
        unreachable!("the fixture only exposes file streams")
    }

    fn send_cli_staged_file<'a>(
        &'a self,
        target: NodeAddress,
        relative_name: &'a str,
        staged_path: &'a Path,
    ) -> Option<Pin<Box<dyn Future<Output = Result<String, LocalApiError>> + Send + 'a>>> {
        Some(Box::pin(async move {
            assert_eq!(target.id, commands::endpoint(self.expected_peer).unwrap());
            assert_eq!(relative_name, "upload.bin");
            let bytes = tokio::fs::read(staged_path).await.unwrap();
            let receipt = receipt(rand::random::<u128>().to_string(), &bytes, relative_name);
            let runtime = self.live.client.runtime();
            register_file_task(&runtime.files.tasks, "send", &receipt, None);
            self.uploaded.lock().unwrap().push(bytes);
            Ok(receipt.id)
        }))
    }

    fn stage_cli_receive_file<'a>(
        &'a self,
        task_id: &'a str,
        receipt: &'a miocube_types::files::FileReceipt,
        dest: &'a Path,
        cancel: CancellationToken,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), LocalApiError>> + Send + 'a>>> {
        Some(Box::pin(async move {
            assert_eq!(task_id, receipt.id);
            assert!(!cancel.is_cancelled());
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(dest)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut file, &self.download)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::flush(&mut file).await.unwrap();
            Ok(())
        }))
    }
}

fn receipt(id: String, bytes: &[u8], name: &str) -> miocube_types::files::FileReceipt {
    use sha2::{Digest, Sha256};
    miocube_types::files::FileReceipt {
        id,
        size: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(bytes)),
        saved_name: name.to_owned(),
    }
}

fn register_file_task(
    tasks: &crate::file_transfer::FileTasks,
    direction: &str,
    receipt: &miocube_types::files::FileReceipt,
    local_path: Option<PathBuf>,
) {
    let mut task = crate::file_transfer::FileTaskStatus::new(
        receipt.id.clone(),
        direction,
        "test-peer".to_owned(),
        receipt.saved_name.clone(),
        receipt.size,
    );
    task.local_path = local_path;
    tasks.begin(task).unwrap();
    tasks.finish(&receipt.id, &Ok(receipt.clone()));
}

#[tokio::test]
async fn host_hooks_stage_cli_uploads_without_a_trailer_and_downloads_with_a_verified_receipt() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let host = Arc::new(FileHost {
        live: Active {
            client: native.clone(),
            cancel: CancellationToken::new(),
        },
        expected_peer: peer,
        uploaded: Mutex::default(),
        download: vec![0x92; 67_777],
    });
    let server = Arc::new(
        LocalApiServer::new_unconfigured(
            profile.path().to_owned(),
            LocalApiHostMode::WindowsService,
            None,
            LeaseRegistry::new(),
        )
        .with_host_hooks(host.clone()),
    );
    for (bytes, half_close) in [(&b""[..], false), (&b""[..], true), (&b"data"[..], false)] {
        let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
        let opened = connect_and_call(
            &mut pipe,
            Request::OpenStream {
                stream: LocalApiStreamSpec::FileSend {
                    peer: peer.to_string(),
                    relative_name: "upload.bin".to_owned(),
                    total_bytes: bytes.len() as u64,
                    sha256_hex: receipt(String::new(), bytes, "").sha256,
                },
            },
        )
        .await
        .unwrap();
        let Response::StreamOpened {
            stream_id,
            receipt: None,
        } = opened
        else {
            panic!("upload did not open: {opened:?}");
        };
        if !bytes.is_empty() {
            let mut frame = vec![crate::windows_service::BinaryChannelKind::LocalApiStream as u8];
            frame.extend_from_slice(bytes);
            crate::windows_service::write_raw_frame(&mut pipe, FrameKind::BinaryPayload, &frame)
                .await
                .unwrap();
        }
        if half_close {
            tokio::io::AsyncWriteExt::shutdown(&mut pipe).await.unwrap();
        }
        assert_eq!(stream_closed(&mut pipe, stream_id).await, (None, None));
        finish(task).await;
    }
    assert_eq!(
        *host.uploaded.lock().unwrap(),
        vec![vec![], vec![], b"data".to_vec()]
    );

    let id = "13".repeat(16);
    let expected = receipt(id.clone(), &host.download, "download.bin");
    let runtime = native.runtime();
    // Managed mode must not require or inspect a Session N filesystem path.
    register_file_task(&runtime.files.tasks, "receive", &expected, None);
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    let opened = connect_and_call(
        &mut pipe,
        Request::OpenStream {
            stream: LocalApiStreamSpec::FileRecv { task_id: id },
        },
    )
    .await
    .unwrap();
    let Response::StreamOpened {
        stream_id,
        receipt: Some(verified),
    } = opened
    else {
        panic!("download did not open: {opened:?}");
    };
    assert_eq!(verified, expected);
    let mut received = Vec::new();
    let mut reader = FrameReader::new();
    while received.len() < expected.size as usize {
        let (kind, body) = reader.read_raw_frame(&mut pipe).await.unwrap();
        assert_eq!(kind, FrameKind::BinaryPayload);
        assert_eq!(
            body[0],
            crate::windows_service::BinaryChannelKind::LocalApiStream as u8
        );
        received.extend_from_slice(&body[1..]);
    }
    assert_eq!(received, host.download);
    assert_eq!(stream_closed(&mut pipe, stream_id).await, (None, None));
    finish(task).await;

    let id = "a7".repeat(16);
    let mut wrong_receipt = receipt(id.clone(), &host.download, "changed.bin");
    wrong_receipt.sha256 = "0".repeat(64);
    register_file_task(&runtime.files.tasks, "receive", &wrong_receipt, None);
    let (mut pipe, task) = connect(server, |_| Ok(context(Operator)));
    assert!(matches!(
        connect_and_call(
            &mut pipe,
            Request::OpenStream {
                stream: LocalApiStreamSpec::FileRecv { task_id: id },
            }
        )
        .await
        .unwrap(),
        Response::Error {
            code: Code::Conflict,
            ..
        }
    ));
    finish(task).await;
    retire(&native).await.unwrap();
}

#[tokio::test]
async fn shutdown_drains_disconnected_lifecycle_work_before_retiring_the_node() {
    let profile = tempfile::tempdir().unwrap();
    let (native, _) = native_fixture(profile.path()).await;
    let server = Arc::new(LocalApiServer::new_with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let blocked_write = native.migration.transition.lock().await;
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Admin)));
    write_json_frame_with_timeout(
        &mut pipe,
        &LocalApiEnvelope {
            request_id: 1,
            request: Request::SetConfig {
                alias: Some("saved during shutdown".into()),
                operator: None,
                clear_operator: false,
            },
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !server.transition.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let shutting_down = tokio::spawn({
        let server = server.clone();
        async move { server.shutdown().await }
    });
    server.lifecycle.stop.cancelled().await;
    assert!(!shutting_down.is_finished());
    drop(blocked_write);
    shutting_down.await.unwrap();
    assert!(
        matches!(server.handle_request(&context(Admin), Request::Status).await,
            Response::Status { snapshot } if snapshot.stage == Stage::Down && snapshot.alias.as_deref() == Some("saved during shutdown")
        )
    );
}

#[tokio::test]
async fn confirmed_localapi_leave_ends_a_guest_grant() {
    use crate::{
        forwarding::Protocol,
        resources::{ResourceConfig, ResourceTable},
        service_policy::{self, Service, ServiceRule},
    };

    let dir = tempfile::tempdir().unwrap();
    let config = ResourceConfig::with_defaults(ResourceTable {
        revision: 2,
        resources: vec![],
    });
    let issuer = NativeClient::create_with_resources(
        dir.path().join("issuer"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    let card = issuer
        .render_recovery_paper(crate::recovery_card::PlaintextPaperConfirmation::Confirmed)
        .await
        .unwrap();
    crate::native_files::write_private(&dir.path().join("card"), card.as_bytes()).unwrap();
    issuer.mark_recovery_exported().await.unwrap();
    issuer.acknowledge_recovery_saved().await.unwrap();
    let target = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    issuer
        .enable_forwarding(Protocol::Tcp, vec![target.local_addr().unwrap()])
        .await
        .unwrap();
    issuer
        .set_service_rule(
            issuer.status().await.node.node_id,
            Service::TcpForward,
            None,
            ServiceRule {
                guests: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let invitation = issuer
        .issue_service_guest(
            issuer.address(),
            Service::TcpForward,
            service_policy::now() + 180,
        )
        .await
        .unwrap();

    let guest = NativeClient::join_guest_with_resources(
        dir.path().join("guest"),
        &invitation,
        Ipv4Addr::LOCALHOST,
        config,
    )
    .await
    .unwrap();
    let active = tokio::time::timeout(Duration::from_secs(15), guest.redeem_guest())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active["stage"], "GuestActive");

    let guest = Arc::new(guest);
    let server = LocalApiServer::new_with_client(
        guest.clone(),
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    assert!(matches!(
        server
            .handle_request(&context(Admin), Request::LeaveNetwork { confirm: false })
            .await,
        Response::Error {
            code: Code::ConfirmationRequired,
            ..
        },
    ));
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(15),
            server.handle_request(&context(Admin), Request::LeaveNetwork { confirm: true })
        )
        .await
        .unwrap(),
        Response::Ok,
    ));
    assert_eq!(
        guest.guest_status().await.unwrap().unwrap()["stage"],
        "GuestEnded"
    );
    server.shutdown().await;
    issuer.close().await.unwrap();
}

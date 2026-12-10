use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use clap::{CommandFactory, Parser};
use miocube_types::{
    DigestId, NetworkId, NodeId, VerifyingKeyId,
    files::FileReceipt,
    host_ipc::{
        FileStateDto, FileTaskStatusDto, LocalApiAccessTier, LocalApiEnvelope, LocalApiErrorCode,
        LocalApiEvent, LocalApiHostMode, LocalApiRequest, LocalApiResponse, LocalApiServerMessage,
        LocalApiStreamSpec, MemberPingDto,
    },
};
use miopunch_native_probe::{
    local_api::{LocalApiConnectionContext, LocalApiServer},
    windows_service::{
        BinaryChannelKind, FrameKind, FrameReader, IpcFrame, WRITE_TIMEOUT,
        ipc::{write_binary_frame_with_timeout, write_json_frame_with_timeout},
    },
};
use tokio::io::{AsyncReadExt as _, DuplexStream};

use crate::{
    Cli,
    cli::{Command, ForwardAction, Protocol, RecoveryCard},
    dispatch_request,
    file_stream::Upload,
    output::{CliError, Exit, Output},
};

pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("miocube-cli-tests-{}-{suffix}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create test directory: {error}"),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn parse(line: &str) -> std::result::Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once("miocube").chain(line.split_whitespace()))
}

#[test]
fn command_tree_accepts_all_commands_and_global_json() {
    Cli::command().debug_assert();
    let cases = [
        "up",
        "down",
        "init --alias office",
        "join credential --precode --alias office",
        "pair --alias office",
        "pair --cancel",
        "set --alias office --operator 1000",
        "set --clear-operator",
        "invite",
        "invite --precode --uses 3 --ttl 900",
        "invite --guest --service terminal --service files --ttl 900 --alias guest",
        "requests",
        "approve request",
        "reject request",
        "leave --yes",
        "reapply",
        "status",
        "peers",
        "ping office -c 2",
        "netcheck",
        "links",
        "links office --throughput",
        "logs --max-bytes 1024",
        "ssh office --workspace work",
        "serve list",
        "serve add 127.0.0.1:8080 --label web --allow office --allow guest",
        "serve remove 127.0.0.1:8080",
        "forward office 127.0.0.1:8080 127.0.0.1:80 --proto udp --bg",
        "forward ls",
        "forward rm forward-id",
        "file send office a.txt b.txt",
        "file recv task -o inbox",
        "file ls",
        "file approve task",
        "file reject task",
        "file cancel task",
        "file resume task",
        "acl show",
        "acl service terminal on",
        "acl service terminal off",
        "acl peer office terminal deny",
        "backup export backup --passphrase-file pw",
        "backup import backup --passphrase-file pw",
        "recovery-card export recovery --paper-plaintext --confirm-plaintext-paper",
        "recovery-card export recovery --passphrase-file pw",
        "recovery-card verify recovery --passphrase-file -",
        "recovery-card ack",
        "admin role office administrator",
        "admin role office member",
        "admin remove office",
        "admin custody",
        "admin rotate",
        "admin rotate --trigger",
        "admin migrate",
        "admin replace-export replacement --passphrase-file -",
        "admin replace-import replacement --passphrase-file pw",
    ];
    for case in cases {
        let parsed =
            parse(&format!("{case} --json")).unwrap_or_else(|error| panic!("{case}: {error}"));
        assert!(parsed.json, "{case}");
    }
    for case in [
        "--json forward ls",
        "forward --json ls",
        "forward ls --json",
    ] {
        let parsed = parse(case).unwrap_or_else(|error| panic!("{case}: {error}"));
        assert!(parsed.json);
        assert!(
            matches!(parsed.command, Command::Forward(args) if matches!(args.action, Some(ForwardAction::Ls)))
        );
    }
    #[cfg(unix)]
    {
        let cli = parse(
            "daemon --data-dir profiles/demo --socket /run/example.sock --operator-uid 1000 --json",
        )
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Daemon {
                operator_uid: Some(1000)
            }
        ));
        assert_eq!(
            cli.endpoint.data_dir.unwrap(),
            PathBuf::from("profiles/demo")
        );
        assert_eq!(
            cli.endpoint.socket.unwrap(),
            PathBuf::from("/run/example.sock")
        );
        assert!(cli.json);
    }
}

#[test]
fn important_flags_and_arguments_survive_parsing() {
    let ssh = parse("--json ssh peer -- ls -la --json").unwrap();
    assert!(ssh.json);
    assert!(matches!(ssh.command, Command::Ssh { peer, command, .. }
        if peer == "peer" && command == ["ls", "-la", "--json"]));
    let join = parse("join --precode token").unwrap();
    assert!(
        matches!(join.command, Command::Join { credential, precode: true, .. } if credential == "token")
    );
    let forward = parse("forward peer local remote --proto udp --bg").unwrap();
    assert!(
        matches!(forward.command, Command::Forward(args) if args.bg && matches!(args.proto, Some(Protocol::Udp)))
    );
    let card =
        parse("recovery-card export card --paper-plaintext --confirm-plaintext-paper").unwrap();
    assert!(matches!(
        card.command,
        Command::RecoveryCard(RecoveryCard::Export {
            paper_plaintext: true,
            confirm_plaintext_paper: true,
            ..
        })
    ));
    let set = parse("set --operator S-1-5-21-1").unwrap();
    assert!(
        matches!(set.command, Command::Set(args) if args.operator.as_deref() == Some("S-1-5-21-1"))
    );
    let endpoint = parse("status --pipe custom --service-name custom-service --socket /other.sock")
        .unwrap()
        .endpoint;
    assert_eq!(endpoint.pipe.as_deref(), Some("custom"));
    assert_eq!(endpoint.service_name.as_deref(), Some("custom-service"));
    assert_eq!(endpoint.socket.as_deref(), Some(Path::new("/other.sock")));
}

#[test]
fn malformed_or_incomplete_arguments_are_usage_errors() {
    for case in [
        "",
        "set",
        "set --operator 1000 --clear-operator",
        "join --precode",
        "pair --cancel --alias name",
        "forward",
        "forward office local",
        "forward rm",
        "forward office local remote --proto http",
        "invite --precode",
        "invite --ttl 300",
        "invite --guest --service files",
        "invite --guest --precode",
        "recovery-card export card --paper-plaintext",
        "recovery-card export card --confirm-plaintext-paper",
        "recovery-card export card --paper-plaintext --confirm-plaintext-paper --passphrase-file pw",
        "ssh peer ls",
        "file send peer",
        "ping peer -c 0",
        "ping peer -c 11",
        "links --throughput",
    ] {
        match parse(case) {
            Ok(_) => panic!("accepted invalid case: {case}"),
            Err(error) => assert_eq!(error.exit_code(), Exit::Usage as i32, "{case}: {error}"),
        }
    }
}

#[test]
fn formatted_output_and_exit_codes_are_stable() {
    let peers = LocalApiResponse::Peers {
        peers: vec![
            miocube_types::host_ipc::LocalApiPeerDto {
                node_id: NodeId::from_bytes([1; 32]),
                alias: Some("office".into()),
                role: miocube_types::host_ipc::MemberRoleDto::Member,
                online: true,
                active_services: vec!["files".into()],
            },
            miocube_types::host_ipc::LocalApiPeerDto {
                node_id: NodeId::from_bytes([2; 32]),
                alias: Some("a".into()),
                role: miocube_types::host_ipc::MemberRoleDto::Administrator,
                online: false,
                active_services: vec![],
            },
        ],
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut output = Output::new(false, &mut stdout, &mut stderr);
    assert_eq!(output.response(&peers, false).unwrap(), Exit::Ok);
    let text = String::from_utf8(std::mem::take(&mut stdout)).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert!(lines[0].starts_with("ALIAS   NODE"));
    assert!(lines[1].starts_with("office  010101"));
    assert!(lines[2].starts_with("a       020202"));

    let mut output = Output::new(true, &mut stdout, &mut stderr);
    output.response(&peers, false).unwrap();
    output.error(&CliError::remote(
        LocalApiErrorCode::AmbiguousPeer,
        "office matches two peers".into(),
    ));
    let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(json["status"], "peers");
    assert_eq!(json["peers"][1]["online"], false);
    let error: serde_json::Value = serde_json::from_slice(&stderr).unwrap();
    assert_eq!(error["code"], "ambiguous_peer");
    assert_eq!(error["status"], "error");

    for (code, expected) in [
        (LocalApiErrorCode::Internal, 1),
        (LocalApiErrorCode::InvalidArgument, 2),
        (LocalApiErrorCode::ConfirmationRequired, 2),
        (LocalApiErrorCode::Unconfigured, 3),
        (LocalApiErrorCode::NotRunning, 3),
        (LocalApiErrorCode::PermissionDenied, 4),
        (LocalApiErrorCode::AmbiguousPeer, 5),
    ] {
        assert_eq!(Exit::from(code) as i32, expected);
    }
}

#[tokio::test]
async fn status_dispatch_uses_the_real_local_api_server() {
    let dir = Scratch::new();
    let server = LocalApiServer::new_unconfigured(
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );
    let (mut client, daemon) = tokio::io::duplex(128);
    // Keep the full LocalAPI server future out of the test future's layout.
    let daemon: Pin<Box<dyn Future<Output = _>>> = Box::pin(server.serve_stream(
        daemon,
        |_| {
            Ok(LocalApiConnectionContext {
                tier: LocalApiAccessTier::ReadOnly,
                caller_id: "duplex-test".into(),
                transport_label: "duplex".into(),
            })
        },
        Default::default(),
    ));
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let call = async {
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let exit = dispatch_request(&mut client, LocalApiRequest::Status, &mut out).await;
        drop(client);
        exit
    };
    let (exit, result) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(call, daemon) })
            .await
            .expect("status exchange stalled");
    result.unwrap();
    assert_eq!(exit.unwrap(), Exit::Unavailable);
    let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(json["snapshot"]["stage"], "unconfigured");
    assert_eq!(json["snapshot"]["access_tier"], "read_only");
    assert!(stderr.is_empty());
}

async fn read_envelope(stream: &mut DuplexStream) -> LocalApiEnvelope {
    let (kind, body) = FrameReader::new().read_raw_frame(stream).await.unwrap();
    assert_eq!(kind, FrameKind::ControlJson);
    serde_json::from_slice(&body).unwrap()
}

async fn message(stream: &mut DuplexStream, message: LocalApiServerMessage) {
    write_json_frame_with_timeout(stream, &message, WRITE_TIMEOUT)
        .await
        .unwrap();
}

#[tokio::test]
async fn dispatch_consumes_live_ping_events_and_keeps_stdout_one_json_value() {
    let (mut client, mut daemon) = tokio::io::duplex(128);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let peer = NodeId::from_bytes([5; 32]);
    let reply = MemberPingDto {
        request_id: 1,
        total_time_us: 4_000,
        response_time_us: Some(1_250),
        failure: None,
        session_id: None,
        network: NetworkId {
            root: VerifyingKeyId::from_bytes([1; 32]),
            genesis: DigestId::from_bytes([2; 32]),
        },
    };
    let server = async {
        let envelope = read_envelope(&mut daemon).await;
        let request_id = envelope.request_id;
        assert!(
            matches!(&envelope.request, LocalApiRequest::PeerPing { peer, count: 1 } if peer == "office")
        );
        message(
            &mut daemon,
            LocalApiServerMessage::Event {
                event: LocalApiEvent::PingReply {
                    request_id,
                    peer,
                    reply: reply.clone(),
                },
            },
        )
        .await;
        message(
            &mut daemon,
            LocalApiServerMessage::Event {
                event: LocalApiEvent::Progress {
                    request_id: request_id + 1,
                    completed: 1,
                    total: None,
                    message: "unrelated".into(),
                },
            },
        )
        .await;
        message(
            &mut daemon,
            LocalApiServerMessage::Response {
                request_id,
                result: LocalApiResponse::PeerPing {
                    peer,
                    replies: vec![reply],
                },
            },
        )
        .await;
    };
    let mut out = Output::new(true, &mut stdout, &mut stderr);
    let call = dispatch_request(
        &mut client,
        LocalApiRequest::PeerPing {
            peer: "office".into(),
            count: 1,
        },
        &mut out,
    );
    let (exit, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(call, server) })
            .await
            .expect("ping exchange stalled");
    assert_eq!(exit.unwrap(), Exit::Ok);
    let event: serde_json::Value = serde_json::from_slice(&stderr).unwrap();
    assert_eq!(event["event"], "ping_reply");
    assert_eq!(event["reply"]["response_time_us"], 1250);
    let response: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(response["status"], "peer_ping");
    assert_eq!(response["replies"][0]["response_time_us"], 1250);
}

#[tokio::test]
async fn upload_uses_a_basename_and_streams_binary_bytes_under_the_callers_identity() {
    let dir = Scratch::new();
    let file = dir.path().join("hello.txt");
    fs::write(&file, b"hello").unwrap();

    let (client, mut daemon) = tokio::io::duplex(128);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let server = async {
        let envelope = read_envelope(&mut daemon).await;
        let LocalApiRequest::OpenStream {
            stream:
                LocalApiStreamSpec::FileSend {
                    peer,
                    relative_name,
                    total_bytes,
                    sha256_hex,
                },
        } = &envelope.request
        else {
            panic!("expected FileSend")
        };
        assert_eq!(peer, "office");
        assert_eq!(relative_name, "hello.txt");
        assert_eq!(*total_bytes, 5);
        assert_eq!(
            sha256_hex,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        message(
            &mut daemon,
            LocalApiServerMessage::Response {
                request_id: envelope.request_id,
                result: LocalApiResponse::StreamOpened {
                    stream_id: 17,
                    receipt: None,
                },
            },
        )
        .await;
        let mut reader = FrameReader::new();
        let IpcFrame::Binary(data) = reader.read_frame(&mut daemon).await.unwrap() else {
            panic!("expected binary frame");
        };
        assert_eq!(data.channel, BinaryChannelKind::LocalApiStream);
        assert_eq!(data.payload, b"hello");
        message(
            &mut daemon,
            LocalApiServerMessage::Event {
                event: LocalApiEvent::StreamClosed {
                    stream_id: 17,
                    error: None,
                    exit_code: None,
                },
            },
        )
        .await;
        let mut extra = [0];
        assert_eq!(
            daemon.read(&mut extra).await.unwrap(),
            0,
            "upload sent a trailer"
        );
    };
    let mut out = Output::new(true, &mut stdout, &mut stderr);
    let send = Upload::open(&file)
        .unwrap()
        .send(client, "office", &mut out);
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(send, server) })
            .await
            .expect("file upload stalled");
    result.unwrap();
    assert!(stdout.is_empty());
}

const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[tokio::test]
async fn download_requires_a_matching_receipt_and_a_complete_verified_stream() {
    for (body, receipt_id, digest, close_error, expected_error) in [
        (
            b"hello".as_slice(),
            Some("task-1"),
            HELLO_SHA256,
            None,
            None,
        ),
        (
            b"hell",
            Some("task-1"),
            HELLO_SHA256,
            None,
            Some("bytes missing"),
        ),
        (
            b"jello",
            Some("task-1"),
            HELLO_SHA256,
            None,
            Some("receipt SHA-256"),
        ),
        (
            b"helloo",
            Some("task-1"),
            HELLO_SHA256,
            None,
            Some("more data"),
        ),
        (b"hello", None, HELLO_SHA256, None, Some("return a receipt")),
        (
            b"hello",
            Some("other-task"),
            HELLO_SHA256,
            None,
            Some("return a receipt"),
        ),
        (
            b"hello",
            Some("task-1"),
            HELLO_SHA256,
            Some(LocalApiErrorCode::Conflict),
            Some("stream closed"),
        ),
    ] {
        let dir = Scratch::new();
        let task = FileTaskStatusDto {
            id: "task-1".into(),
            direction: "receive".into(),
            peer: "office".into(),
            name: "hello.txt".into(),
            directory: false,
            size: 5,
            bytes: 5,
            state: FileStateDto::Complete,
            attempts: 1,
            resumed_bytes: 0,
            receipt: None,
            local_path: None,
            error: None,
            can_check_saved: false,
            transport: None,
        };
        let (client, mut daemon) = tokio::io::duplex(128);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let destination = dir.path().join("hello.txt");
        let server = async {
            let envelope = read_envelope(&mut daemon).await;
            assert!(matches!(&envelope.request, LocalApiRequest::OpenStream {
                stream: LocalApiStreamSpec::FileRecv { task_id }
            } if task_id == "task-1"));
            message(
                &mut daemon,
                LocalApiServerMessage::Response {
                    request_id: envelope.request_id,
                    result: LocalApiResponse::StreamOpened {
                        stream_id: 18,
                        receipt: receipt_id.map(|id| FileReceipt {
                            id: id.into(),
                            size: 5,
                            sha256: digest.into(),
                            saved_name: "hello.txt".into(),
                        }),
                    },
                },
            )
            .await;
            if receipt_id != Some("task-1") {
                return;
            }
            write_binary_frame_with_timeout(
                &mut daemon,
                BinaryChannelKind::LocalApiStream,
                body,
                WRITE_TIMEOUT,
            )
            .await
            .unwrap();
            assert!(!destination.exists());
            if body.len() > 5 {
                return;
            }
            message(
                &mut daemon,
                LocalApiServerMessage::Event {
                    event: LocalApiEvent::StreamClosed {
                        stream_id: 18,
                        error: close_error,
                        exit_code: None,
                    },
                },
            )
            .await;
        };
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let recv = crate::file_stream::receive(client, &task, dir.path(), &mut out);
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(recv, server) })
                .await
                .expect("file download stalled");
        if let Some(expected) = expected_error {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        } else {
            assert_eq!(result.unwrap(), (destination.clone(), 5));
            assert_eq!(fs::read(destination).unwrap(), body);
        }
    }
}

async fn with_local_api<T>(
    server: &LocalApiServer,
    exchange: impl AsyncFnOnce(DuplexStream) -> T,
) -> T {
    let (client, daemon) = tokio::io::duplex(128 * 1024);
    let daemon: Pin<Box<dyn Future<Output = _>>> = Box::pin(server.serve_stream(
        daemon,
        |_| {
            Ok(LocalApiConnectionContext {
                tier: LocalApiAccessTier::Admin,
                caller_id: "file-cli-test".into(),
                transport_label: "duplex".into(),
            })
        },
        Default::default(),
    ));
    let (result, served) = tokio::join!(exchange(client), daemon);
    served.unwrap();
    result
}

#[tokio::test]
async fn real_local_api_sends_and_receives_empty_and_nonempty_files() {
    use std::{net::Ipv4Addr, sync::Arc};

    use miopunch_native_probe::{
        file_transfer::FileState,
        manual_admission::AdmissionStage,
        native_client::{FileReceiveFolder, NativeClient},
        resources::{ResourceConfig, ResourceTable},
        service_policy::{self, Service, ServiceRule},
    };

    let dir = Scratch::new();
    tokio::time::timeout(Duration::from_secs(60), async {
        let provider_path = dir.path().join("provider");
        let sender_path = dir.path().join("sender");
        let inbox = dir.path().join("inbox");
        let download_dir = dir.path().join("download");
        fs::create_dir(&inbox).unwrap();
        fs::create_dir(&download_dir).unwrap();
        let config = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![],
        });
        let provider = Arc::new(
            NativeClient::create_with_resources(
                &provider_path,
                Ipv4Addr::LOCALHOST,
                config.clone(),
            )
            .await
            .unwrap(),
        );
        let download_server = LocalApiServer::new_with_client(
            provider.clone(),
            provider_path,
            LocalApiHostMode::Standalone,
            None,
            Default::default(),
        );
        provider
            .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        with_local_api(&download_server, async |mut client| {
            assert_eq!(
                dispatch_request(
                    &mut client,
                    LocalApiRequest::AcknowledgeRecoverySaved,
                    &mut out
                )
                .await
                .unwrap(),
                Exit::Ok,
            );
        })
        .await;

        let invitation = provider
            .issue_precode(service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let sender = Arc::new(
            NativeClient::join_with_resources(
                &sender_path,
                &invitation,
                Ipv4Addr::LOCALHOST,
                config,
            )
            .await
            .unwrap(),
        );
        assert_eq!(
            sender.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        let provider_id = provider.status().await.node.node_id;
        provider
            .set_service_rule(
                provider_id,
                Service::Files,
                None,
                ServiceRule {
                    allowed: [sender.status().await.node.node_id].into_iter().collect(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        provider
            .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(inbox))
            .await
            .unwrap();
        provider.enable_preferred_files().await.unwrap();
        sender.sync_services(provider.address()).await.unwrap();
        let peer = NodeId::from_bytes(*provider_id.as_bytes()).to_string();
        let upload_server = LocalApiServer::new_with_client(
            sender.clone(),
            sender_path,
            LocalApiHostMode::Standalone,
            None,
            Default::default(),
        );

        for (name, body, digest) in [
            ("empty.txt", b"".as_slice(), EMPTY_SHA256),
            ("hello.txt", b"hello".as_slice(), HELLO_SHA256),
        ] {
            let source = dir.path().join(name);
            fs::write(&source, body).unwrap();
            let send = with_local_api(&upload_server, async |client| {
                Upload::open(&source)
                    .unwrap()
                    .send(client, &peer, &mut out)
                    .await
            });
            let approve = async {
                loop {
                    if let Some(task) = provider
                        .file_tasks()
                        .into_iter()
                        .find(|task| task.name == name && task.direction == "receive")
                    {
                        if task.state == FileState::AwaitingApproval {
                            assert!(provider.approve_file(&task.id).unwrap());
                            break;
                        }
                        if task.state == FileState::Complete {
                            break;
                        }
                        assert!(!task.state.terminal(), "receive failed: {task:?}");
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::try_join!(send, async {
                approve.await;
                Ok(())
            })
            .unwrap();
            let task = provider
                .file_tasks()
                .into_iter()
                .find(|task| task.name == name && task.direction == "receive")
                .unwrap();
            assert_eq!(task.state, FileState::Complete);
            assert_eq!(task.receipt.as_ref().unwrap().sha256, digest);
            let record = with_local_api(&download_server, async |mut client| {
                let response =
                    crate::transport::call(&mut client, LocalApiRequest::FilesList, |event| {
                        out.event(event)
                    })
                    .await
                    .unwrap();
                let LocalApiResponse::Files { tasks } = response else {
                    panic!("expected file tasks");
                };
                tasks.into_iter().find(|entry| entry.id == task.id).unwrap()
            })
            .await;
            let (path, size) = with_local_api(&download_server, async |client| {
                crate::file_stream::receive(client, &record, &download_dir, &mut out).await
            })
            .await
            .unwrap();
            assert_eq!(path, download_dir.join(name));
            assert_eq!(size, body.len() as u64);
            assert_eq!(fs::read(&path).unwrap(), body);

            if !body.is_empty() {
                let saved = task.saved_receive_path().unwrap();
                // The real server must reject both a same-length substitution and
                // a truncated source before it opens a receipt-backed stream.
                fs::remove_file(path).unwrap();
                for changed in [b"jello".as_slice(), b"hell".as_slice()] {
                    fs::write(saved, changed).unwrap();
                    let error = with_local_api(&download_server, async |client| {
                        crate::file_stream::receive(client, &record, &download_dir, &mut out).await
                    })
                    .await
                    .unwrap_err();
                    assert!(error.to_string().contains("receive receipt"), "{error}");
                    assert!(!download_dir.join(name).exists());
                    assert!(fs::read_dir(&download_dir).unwrap().all(|entry| {
                        !entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .ends_with(".partial")
                    }));
                }
            }
        }
        drop(sender);
        drop(provider);
        upload_server.shutdown().await;
        download_server.shutdown().await;
    })
    .await
    .expect("real LocalAPI file round trips stalled");
}

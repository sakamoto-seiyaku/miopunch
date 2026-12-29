//! Live transport revocation checks. Each fixture owns its relay and clients.
use crate::common::{grant_member_forward, grant_member_service, spawn_local_relay_config};
use miocube_native::{
    clipboard::{ClipboardError, Format},
    desktop_stream::{
        Codec, CtrlAltDelOutcome, DesktopStreamHost, Frame, HostSession, HostStreamItem,
        SasDispatcher, VerifiedCapture, Viewer,
    },
    device_operation::{DeviceAction, DeviceOperation},
    file_transfer::{FileError, FileFuture, FileSource, FileState, FileTaskStatus},
    forwarding::{Exchange, Protocol},
    manual_admission::AdmissionStage,
    native_client::{ClientError, NativeClient},
    service_policy::{self, Service, ServiceRule},
    terminal::{TerminalInput, TerminalProvider, TerminalRequest},
    web::WebRequest,
    windows_service::{
        AgentBridgeHub, BinaryChannelKind, CAP_CLIPBOARD_V1, ClipboardChunkSubkind, CollabClient,
        CollabControl, CompanionRemoteClipboardBridge, IpcError, LeaseRegistry, ServiceConfig,
        ValidatedPipeClient,
        user_bridge::{ServiceLinkLog, UserBridgeHub, UserControlClient},
    },
};
use miocube_types::host_ipc::{UserControlRequest, UserControlResponse};
use std::{
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_revocation_and_disable_physically_tear_down_live_session() {
    for disable in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (relay, _, resources) = spawn_local_relay_config(true).await;
        let provider = NativeClient::create_with_resources(
            root.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        let mut consumer = None;
        let result = async {
            provider
                .export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
                .await?;
            provider.acknowledge_recovery_saved().await?;
            let invitation = provider
                .issue_precode(service_policy::now() + 300, Some(1))
                .await?;
            consumer = Some(
                NativeClient::join_with_resources(
                    root.path().join("consumer"),
                    &invitation,
                    Ipv4Addr::LOCALHOST,
                    resources,
                )
                .await?,
            );
            let consumer = consumer.as_ref().unwrap();
            if consumer.request_admission(&invitation).await? != AdmissionStage::Complete {
                return Err("terminal admission incomplete".into());
            }
            let revision = grant_member_service(
                &provider,
                Service::Terminal,
                [consumer.status().await.node.node_id],
            )
            .await?;
            grant_member_service(
                &provider,
                Service::Files,
                [consumer.status().await.node.node_id],
            )
            .await?;
            let inbox = root.path().join("inbox");
            provider.enable_files(&inbox).await?;
            let terminal = TerminalProvider {
                directory: root
                    .path()
                    .join("terminal")
                    .to_str()
                    .ok_or("terminal path encoding")?
                    .into(),
                distribution: None,
            };
            provider.enable_terminal(terminal.clone()).await?;
            provider.sync_services(consumer.address()).await?;
            let workspace = consumer
                .request_terminal(provider.address(), TerminalRequest::Create { workspace: None })
                .await?["workspace"]
                .as_str()
                .ok_or("workspace missing")?
                .to_owned();
            let id = consumer
                .attach_terminal(provider.address(), workspace.clone(), 80, 24)
                .await?["id"]
                .as_str()
                .ok_or("attachment missing")?
                .to_owned();
            assert_terminal_output(consumer, &id, "READY").await?;
            let unrelated = LiveFile::start(&provider, consumer).await;
            let terminal_status = provider.terminal_status();
            unrelated.assert_shared_connection(&terminal_status["operations"][0]["transport"]);
            let denied_revision = if disable {
                provider.disable_terminal().await?;
                None
            } else {
                Some(
                    provider
                        .set_service_rule(
                            provider.status().await.node.node_id,
                            Service::Terminal,
                            Some(revision),
                            ServiceRule::default(),
                        )
                        .await?,
                )
            };
            wait_for(
                TEARDOWN,
                "provider terminal and tmux process owners to settle",
                || {
                    let status = provider.terminal_status();
                    status["active_operations"] == 0
                        && status["attachment_process_owners"] == 0
                        && status["process_cleanup_unknown"] == false
                },
            )
            .await;
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    match consumer
                        .read_terminal(&id, Duration::from_millis(100))
                        .await
                    {
                        Err(_) => break,
                        Ok(value) if value["attached"] == false => break,
                        Ok(_) => {}
                    }
                }
            })
            .await
            .map_err(|_| "timed out waiting for the consumer's live terminal attachment to end")?;
            if tokio::time::timeout(
                Duration::from_secs(5),
                consumer.request_terminal(provider.address(), TerminalRequest::Create { workspace: None }),
            )
            .await
            .map_err(|_| "timed out waiting for the post-revocation terminal Create response")?
            .is_ok()
            {
                return Err("new terminal opened after revocation".into());
            }
            unrelated.complete(&provider, &inbox).await;

            if disable {
                provider.enable_terminal(terminal).await?;
            } else {
                provider
                    .set_service_rule(
                        provider.status().await.node.node_id,
                        Service::Terminal,
                        denied_revision,
                        ServiceRule {
                            allowed: [consumer.status().await.node.node_id].into_iter().collect(),
                            ..ServiceRule::default()
                        },
                    )
                    .await?;
            }
            consumer.sync_services(provider.address()).await?;
            let reopened = consumer
                .attach_terminal(provider.address(), workspace.clone(), 80, 24)
                .await?;
            let reopened_id = reopened["id"]
                .as_str()
                .ok_or("missing reopened attachment")?;
            assert_terminal_output(consumer, reopened_id, "RESTORED").await?;
            let detached = consumer.detach_terminal(reopened_id).await?;
            assert_eq!(detached["failed"], false, "{detached}");
            assert_eq!(detached["workspace_ended"], false, "{detached}");
            consumer
                .request_terminal(provider.address(), TerminalRequest::End { workspace })
                .await?;
            Ok::<_, ClientError>(())
        }
        .await;
        let consumer_cleanup = if let Some(client) = consumer {
            client.close().await
        } else {
            Ok(())
        };
        let provider_cleanup = provider.close().await;
        let _ = relay.shutdown().await;
        assert!(
            result.is_ok() && consumer_cleanup.is_ok() && provider_cleanup.is_ok(),
            "disable={disable} result={result:?} consumer_cleanup={consumer_cleanup:?} provider_cleanup={provider_cleanup:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarding_revocation_and_whitelist_removal_physically_tear_down_live_tunnel() {
    for remove_target in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (relay, _, resources) = spawn_local_relay_config(true).await;
        let provider = NativeClient::create_with_resources(
            root.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        let mut consumer = None;
        let result = async {
            provider
                .export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
                .await?;
            provider.acknowledge_recovery_saved().await?;
            let invitation = provider
                .issue_precode(service_policy::now() + 300, Some(1))
                .await?;
            consumer = Some(
                NativeClient::join_with_resources(
                    root.path().join("consumer"),
                    &invitation,
                    Ipv4Addr::LOCALHOST,
                    resources,
                )
                .await?,
            );
            let consumer = consumer.as_ref().unwrap();
            if consumer.request_admission(&invitation).await? != AdmissionStage::Complete {
                return Err("forward admission incomplete".into());
            }
            let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let target_addr = target.local_addr()?;
            provider
                .enable_forwarding(Protocol::Tcp, vec![target_addr])
                .await?;
            let peer = consumer.status().await.node.node_id;
            let revision = grant_member_service(&provider, Service::TcpForward, [peer]).await?;
            let mut whitelist = provider.serve_whitelist();
            let rule = whitelist
                .rules()
                .iter()
                .find(|rule| rule.target == target_addr)
                .ok_or("target rule missing")?
                .id
                .clone();
            whitelist.allow_peer(&rule, peer)?;
            provider.set_serve_whitelist(whitelist.clone()).await?;
            grant_member_service(&provider, Service::Files, [peer]).await?;
            let inbox = root.path().join("inbox");
            provider.enable_files(&inbox).await?;
            provider.sync_services(consumer.address()).await?;
            let listener = consumer
                .start_forwarding(
                    provider.address(),
                    Protocol::Tcp,
                    target_addr,
                    (Ipv4Addr::LOCALHOST, 0).into(),
                )
                .await?;
            let listen: std::net::SocketAddr = listener["listen"]
                .as_str()
                .ok_or("listener address missing")?
                .parse()?;
            let id = listener["id"]
                .as_str()
                .ok_or("listener id missing")?
                .to_owned();
            let mut app = TcpStream::connect(listen).await?;
            let (mut socket, _) =
                tokio::time::timeout(Duration::from_secs(10), target.accept()).await??;
            app.write_all(b"live").await?;
            let mut bytes = [0; 4];
            tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut bytes)).await??;
            if &bytes != b"live" {
                return Err("forward precondition bytes differ".into());
            }
            let unrelated = LiveFile::start(&provider, consumer).await;
            let forwarding = provider.forwarding_status();
            unrelated.assert_shared_connection(&forwarding["flows"][0]["transport"]);
            if remove_target {
                whitelist.remove(&rule).ok_or("target rule disappeared")?;
                provider.set_serve_whitelist(whitelist).await?;
            } else {
                provider
                    .set_service_rule(
                        provider.status().await.node.node_id,
                        Service::TcpForward,
                        Some(revision),
                        ServiceRule::default(),
                    )
                    .await?;
            }
            for stream in [&mut app, &mut socket] {
                let mut byte = [0];
                match tokio::time::timeout(Duration::from_secs(4), stream.read(&mut byte)).await? {
                    Ok(0) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::BrokenPipe
                        ) => {}
                    _ => return Err("revoked tunnel remained open".into()),
                }
            }
            match tokio::time::timeout(TEARDOWN, TcpStream::connect(listen)).await? {
                Ok(mut denied) => {
                    // Revocation can race the local connect with listener
                    // teardown. Either the socket closes or the dial is refused.
                    if let Err(error) = denied.write_all(b"denied").await {
                        if !matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::BrokenPipe
                        ) {
                            return Err(error.into());
                        }
                    }
                    assert_tcp_closed(&mut denied).await;
                }
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
                Err(error) => return Err(error.into()),
            }
            // The old listener proves teardown, not provider authorization.
            // A new exchange must receive the provider's rejection while the
            // original target is still listening and able to accept a dial.
            let denied = tokio::time::timeout(
                TEARDOWN,
                consumer.forward_exchange(
                    provider.address(),
                    Exchange::Tcp { response_bytes: 1 },
                    target_addr,
                    b"denied",
                ),
            )
            .await?
            .expect_err("provider accepted a fresh forward to the revoked target");
            let denial = denied
                .downcast_ref::<io::Error>()
                .expect("forward rejection must be an I/O denial");
            assert_eq!(
                denial.kind(),
                io::ErrorKind::PermissionDenied,
                "unexpected fresh forward failure: {denial}",
            );
            assert_eq!(denial.to_string(), "forward opening rejected");
            if tokio::time::timeout(Duration::from_millis(200), target.accept())
                .await
                .is_ok()
            {
                return Err("new forward reached revoked target".into());
            }
            consumer.stop_forwarding(&id).await?;
            if consumer.forwarding_status()["listeners"]
                .as_array()
                .is_none_or(|listeners| !listeners.is_empty())
            {
                return Err("forward listener leaked after stop".into());
            }
            unrelated.complete(&provider, &inbox).await;
            Ok::<_, ClientError>(())
        }
        .await;
        let consumer_cleanup = if let Some(client) = consumer {
            client.close().await
        } else {
            Ok(())
        };
        let provider_cleanup = provider.close().await;
        let _ = relay.shutdown().await;
        assert!(
            result.is_ok() && consumer_cleanup.is_ok() && provider_cleanup.is_ok(),
            "remove_target={remove_target} result={result:?} consumer_cleanup={consumer_cleanup:?} provider_cleanup={provider_cleanup:?}"
        );
    }
}

const START: Duration = Duration::from_secs(15);
const TEARDOWN: Duration = Duration::from_secs(4);

async fn assert_terminal_output(
    consumer: &NativeClient,
    id: &str,
    suffix: &str,
) -> Result<(), ClientError> {
    // Split the marker in the command so an echoed input cannot satisfy it.
    consumer
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: format!("stty -echo; printf 'TEARDOWN_'; printf '{suffix}\\n'\n")
                    .into_bytes(),
            },
        )
        .await?;
    let marker = format!("TEARDOWN_{suffix}");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut bytes = Vec::new();
        loop {
            let message = consumer
                .read_terminal(id, Duration::from_millis(100))
                .await?;
            if message["attached"] == false {
                return Err("terminal detached before running the probe".into());
            }
            if message["message"]["type"] == "bytes" {
                let chunk: Vec<u8> = serde_json::from_value(message["message"]["data"].clone())?;
                bytes.extend(chunk);
                if bytes.windows(marker.len()).any(|w| w == marker.as_bytes()) {
                    return Ok(());
                }
            }
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for terminal to emit {marker}"))?
}

pub(super) async fn admitted_peer(
    owner: &NativeClient,
    root: &std::path::Path,
    name: &str,
    resources: miocube_native::resources::ResourceConfig,
) -> NativeClient {
    let invite = owner
        .issue_precode(service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    let peer =
        NativeClient::join_with_resources(root.join(name), &invite, Ipv4Addr::LOCALHOST, resources)
            .await
            .unwrap();
    assert_eq!(
        peer.request_admission(&invite).await.unwrap(),
        AdmissionStage::Complete
    );
    peer
}

pub(super) async fn wait_for(budget: Duration, description: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(budget, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {description}"));
}

pub(super) async fn new_owner(
    root: &std::path::Path,
    resources: miocube_native::resources::ResourceConfig,
) -> NativeClient {
    let owner =
        NativeClient::create_with_resources(root.join("owner"), Ipv4Addr::LOCALHOST, resources)
            .await
            .unwrap();
    owner
        .export_recovery_card_to(root.join("card"), Some("test-passphrase"))
        .await
        .unwrap();
    owner.acknowledge_recovery_saved().await.unwrap();
    owner
}

async fn live_tcp(provider: &NativeClient, consumer: &NativeClient) -> (TcpStream, TcpStream) {
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = target.local_addr().unwrap();
    grant_member_forward(
        provider,
        Protocol::Tcp,
        addr,
        consumer.status().await.node.node_id,
    )
    .await
    .unwrap();
    provider
        .enable_forwarding(Protocol::Tcp, vec![addr])
        .await
        .unwrap();
    consumer.sync_services(provider.address()).await.unwrap();
    let listener = consumer
        .start_forwarding(
            provider.address(),
            Protocol::Tcp,
            addr,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await
        .unwrap();
    let addr: SocketAddr = listener["listen"].as_str().unwrap().parse().unwrap();
    let mut app = TcpStream::connect(addr).await.unwrap();
    app.write_all(b"open").await.unwrap();
    let (mut socket, _) = tokio::time::timeout(START, target.accept())
        .await
        .unwrap()
        .unwrap();
    let mut bytes = [0; 4];
    tokio::time::timeout(START, socket.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&bytes, b"open");
    (app, socket)
}

async fn assert_tcp_reply(app: &mut TcpStream, target: &mut TcpStream) {
    target.write_all(b"still live").await.unwrap();
    let mut bytes = [0; 10];
    tokio::time::timeout(TEARDOWN, app.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&bytes, b"still live");
}

fn tcp_carrier(client: &NativeClient) -> (u64, String) {
    let status = client.forwarding_status();
    let flows = status["flows"].as_array().unwrap();
    assert_eq!(flows.len(), 1, "{status}");
    let transport = &flows[0]["transport"];
    let stream = transport["stream"].as_str().unwrap().to_owned();
    assert!(!stream.is_empty(), "{status}");
    (transport["connection"].as_u64().unwrap(), stream)
}

async fn assert_tcp_closed(socket: &mut TcpStream) {
    let mut byte = [0];
    match tokio::time::timeout(TEARDOWN, socket.read(&mut byte))
        .await
        .unwrap()
    {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            ) => {}
        result => panic!("expected socket closure, got {result:?}"),
    }
}

struct PacedFile {
    size: u64,
    hashed: bool,
}

impl FileSource for PacedFile {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            // The first pass hashes the offer. Pace only the live body pass so
            // the receiver has real progress but cannot finish before revocation.
            if self.hashed {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if offset + length as u64 == self.size {
                self.hashed = true;
            }
            Ok(vec![0x6d; length])
        })
    }
}

fn file_task(client: &NativeClient, id: &str) -> Option<FileTaskStatus> {
    client.file_tasks().into_iter().find(|task| task.id == id)
}

struct HeldFileBody {
    release: CancellationToken,
    hashed: bool,
}

const LIVE_FILE_SIZE: u64 = 2 * 1024 * 1024;
const LIVE_FILE_NAME: &str = "unrelated.bin";

impl FileSource for HeldFileBody {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            // Hash the full source, send one real body chunk, then hold the
            // rest until the targeted service has been torn down.
            if self.hashed && offset > 0 {
                self.release.cancelled().await;
            }
            self.hashed |= offset + length as u64 == LIVE_FILE_SIZE;
            Ok(vec![0x6d; length])
        })
    }
}

struct LiveFile {
    original: FileTaskStatus,
    release: CancellationToken,
}

impl LiveFile {
    async fn start(provider: &NativeClient, consumer: &NativeClient) -> Self {
        let release = CancellationToken::new();
        let id = consumer
            .start_file(
                provider.address().id,
                LIVE_FILE_NAME.into(),
                LIVE_FILE_SIZE,
                HeldFileBody {
                    release: release.clone(),
                    hashed: false,
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(task) = file_task(provider, &id) {
                    assert!(
                        !task.state.terminal(),
                        "file ended before policy change: {task:?}"
                    );
                    if task.state == FileState::Transferring && task.bytes > 0 {
                        assert!(task.bytes < LIVE_FILE_SIZE);
                        return Self {
                            original: task,
                            release,
                        };
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("unrelated file did not start before the policy change")
    }

    fn assert_shared_connection(&self, targeted_transport: &serde_json::Value) {
        let transport = self.original.transport.as_ref().unwrap();
        assert!(
            transport["connection"].is_u64()
                && transport["stream"].as_str().is_some_and(|s| !s.is_empty()),
            "{transport}"
        );
        assert!(
            targeted_transport["stream"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{targeted_transport}"
        );
        assert_eq!(transport["connection"], targeted_transport["connection"]);
        assert_ne!(transport["stream"], targeted_transport["stream"]);
    }

    async fn complete(self, provider: &NativeClient, inbox: &std::path::Path) {
        let live = file_task(provider, &self.original.id).unwrap();
        assert_eq!(live.state, FileState::Transferring, "{live:?}");
        self.assert_original_transport(&live);
        self.release.cancel();
        wait_for(
            Duration::from_secs(10),
            "original unrelated file to finish",
            || file_task(provider, &self.original.id).is_some_and(|task| task.state.terminal()),
        )
        .await;
        let saved = file_task(provider, &self.original.id).unwrap();
        assert_eq!(saved.state, FileState::Complete, "{saved:?}");
        self.assert_original_transport(&saved);
        assert_eq!(
            std::fs::read(inbox.join(LIVE_FILE_NAME)).unwrap(),
            vec![0x6d; LIVE_FILE_SIZE as usize]
        );
    }

    fn assert_original_transport(&self, task: &FileTaskStatus) {
        let before = self.original.transport.as_ref().unwrap();
        let after = task.transport.as_ref().unwrap();
        assert_eq!(after["connection"], before["connection"]);
        assert_eq!(after["stream"], before["stream"]);
        assert_eq!(task.attempts, self.original.attempts);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_acl_revocation_and_disable_physically_tear_down_active_transfer() {
    for disable in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (relay, _, resources) = spawn_local_relay_config(true).await;
        let provider = new_owner(root.path(), resources.clone()).await;
        let consumer = admitted_peer(&provider, root.path(), "consumer", resources).await;
        let (mut app, mut target) = live_tcp(&provider, &consumer).await;
        let original_tcp = tcp_carrier(&provider);
        let revision = grant_member_service(
            &provider,
            Service::Files,
            [consumer.status().await.node.node_id],
        )
        .await
        .unwrap();
        let inbox = root.path().join("inbox");
        provider.enable_files(&inbox).await.unwrap();
        consumer.sync_services(provider.address()).await.unwrap();

        let size = 16 * 1024 * 1024;
        let id = consumer
            .start_file(
                provider.address().id,
                "in-flight.bin".into(),
                size,
                PacedFile {
                    size,
                    hashed: false,
                },
            )
            .await
            .unwrap();
        wait_for(
            START,
            "receiver to save partial bytes on the live stream",
            || {
                file_task(&provider, &id).is_some_and(|task| {
                    task.state == FileState::Transferring && task.bytes > 0 && task.bytes < size
                })
            },
        )
        .await;

        let partials: Vec<_> = std::fs::read_dir(&inbox)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "partial"))
            .collect();
        let [partial] = partials.as_slice() else {
            panic!("expected one real staged file before revocation, got {partials:?}");
        };
        assert!(partial.metadata().unwrap().len() > 0);
        let expected = if disable {
            FileError::ServiceDisabled
        } else {
            FileError::AccessRevoked
        };
        tokio::time::timeout(TEARDOWN, async {
            if disable {
                provider.disable_files().await.unwrap();
            } else {
                provider
                    .set_service_rule(
                        provider.status().await.node.node_id,
                        Service::Files,
                        Some(revision),
                        ServiceRule::default(),
                    )
                    .await
                    .unwrap();
            }
            // Do not sync from the sender before observing its original stream
            // fail: the provider must interrupt it without sender-side polling.
            wait_for(
                TEARDOWN,
                "both original file endpoints and the staging file to settle",
                || {
                    let mut ended = true;
                    for node in [&provider, &consumer] {
                        let task = file_task(node, &id).unwrap();
                        if task.state.terminal() {
                            assert_ne!(task.state, FileState::Complete, "{task:?}");
                            assert_eq!(task.error, Some(expected), "{task:?}");
                        } else {
                            ended = false;
                        }
                    }
                    ended && !partial.try_exists().unwrap()
                },
            )
            .await;
        })
        .await
        .unwrap_or_else(|_| panic!("live file teardown exceeded {TEARDOWN:?}, disable={disable}"));
        assert!(!inbox.join("in-flight.bin").exists());

        let probe = root.path().join("denied.txt");
        std::fs::write(&probe, b"must not arrive").unwrap();
        let denied = tokio::time::timeout(TEARDOWN, consumer.send_file(provider.address(), &probe))
            .await
            .expect("new file offer did not get a decision");
        let is_policy_denial = |error| match error {
            FileError::Rejected | FileError::AccessRevoked => true,
            FileError::ServiceDisabled => disable,
            _ => false,
        };
        match denied {
            Ok(offer) => {
                wait_for(TEARDOWN, "new file offer to fail closed", || {
                    file_task(&consumer, &offer).is_some_and(|task| task.state.terminal())
                })
                .await;
                let task = file_task(&consumer, &offer).unwrap();
                assert_ne!(task.state, FileState::Complete, "{task:?}");
                assert!(task.error.is_some_and(is_policy_denial), "{task:?}");
                assert!(file_task(&provider, &offer).is_none());
            }
            Err(error) => assert!(
                error
                    .downcast_ref::<FileError>()
                    .copied()
                    .is_some_and(is_policy_denial),
                "unexpected file offer failure: {error}",
            ),
        }
        assert!(!inbox.join("denied.txt").exists());
        assert_tcp_reply(&mut app, &mut target).await;
        assert_eq!(tcp_carrier(&provider), original_tcp);

        consumer.close().await.unwrap();
        provider.close().await.unwrap();
        relay.shutdown().await.unwrap();
    }
}

struct NoSas;

impl SasDispatcher for NoSas {
    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        (CtrlAltDelOutcome::Unavailable, None)
    }
}

/// The local clipboard boundary speaks the production Conn #1/#3 protocol
/// over duplex pipes. Clipboard requests between the two nodes use real
/// admitted member transport; no OS clipboard, window station or fake network
/// transport is required on the test runner.
struct ClipboardCompanion {
    hub: Arc<UserBridgeHub>,
    stop: CancellationToken,
    control: UserControlClient,
    collab: CollabClient,
    messages: mpsc::Receiver<CollabControl>,
    tasks: [tokio::task::JoinHandle<Result<(), IpcError>>; 2],
}

impl ClipboardCompanion {
    async fn attach(client: Arc<NativeClient>, path: std::path::PathBuf) -> Self {
        let stop = CancellationToken::new();
        let hub = UserBridgeHub::with_service_node_host(
            ServiceConfig::new(None, Some(path)).unwrap(),
            AgentBridgeHub::new(Arc::new(NoSas)),
            LeaseRegistry::new(),
            ServiceLinkLog::Inactive,
            stop.clone(),
        );
        hub.service_node_host()
            .unwrap()
            .set_external_client(Some(client.clone()))
            .await;
        let (pid, session_id) = (1001, 1);
        let (control, conn1) = hub
            .connect_control_duplex(pid, session_id, stop.clone())
            .await
            .unwrap();
        let (local, server) = tokio::io::duplex(64 * 1024);
        let (server_hub, server_stop) = (hub.clone(), stop.clone());
        let conn3 = tokio::spawn(async move {
            server_hub
                .serve_connection(
                    server,
                    ValidatedPipeClient { pid, session_id },
                    server_stop,
                    CancellationToken::new(),
                    move || Some(session_id),
                )
                .await
        });
        let (collab, messages) = CollabClient::connect_stream(
            local,
            pid,
            session_id,
            vec![CAP_CLIPBOARD_V1.into()],
            stop.clone(),
        )
        .await
        .unwrap();
        // The real companion forwards a baseline even when the clipboard is empty.
        collab
            .conn()
            .send_control(CollabControl::ClipboardSnapshot {
                revision: 0,
                formats: vec![],
                owned: false,
            })
            .await
            .unwrap();
        tokio::time::timeout(START, async {
            loop {
                let status = client.clipboard_status().await.unwrap();
                if status["capability"]["write"] == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("clipboard host did not observe the companion baseline");
        let enabled = control
            .call(UserControlRequest::SetClipboardEnabled { enabled: true })
            .await
            .unwrap();
        assert!(matches!(enabled, UserControlResponse::Ok), "{enabled:?}");
        Self {
            hub,
            stop,
            control,
            collab,
            messages,
            tasks: [conn1, conn3],
        }
    }

    async fn close(self) {
        self.control.disconnect();
        self.stop.cancel();
        self.collab.close("test_complete").await;
        for task in self.tasks {
            tokio::time::timeout(TEARDOWN, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        self.hub
            .service_node_host()
            .unwrap()
            .set_external_client(None)
            .await;
        self.hub.service_node_host().unwrap().shutdown().await;
    }
}

async fn install_plain_text(from: &ClipboardCompanion, to: &mut ClipboardCompanion) -> u64 {
    from.collab
        .conn()
        .send_control(CollabControl::ClipboardSnapshot {
            revision: 1,
            formats: vec![Format::PlainUtf8],
            owned: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(START, async {
        loop {
            if let CollabControl::ClipboardInstallDelayedRequest {
                req_id,
                entry_id,
                expected_revision,
                formats,
                ..
            } = to
                .messages
                .recv()
                .await
                .expect("receiver companion disconnected")
            {
                assert_eq!(expected_revision, 0);
                assert_eq!(formats, [Format::PlainUtf8]);
                to.collab
                    .conn()
                    .send_control(CollabControl::ClipboardInstallDelayedResponse {
                        req_id,
                        result: Ok(()),
                    })
                    .await
                    .unwrap();
                break entry_id;
            }
        }
    })
    .await
    .expect("live clipboard snapshot was not installed")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_revocation_and_disable_physically_tear_down_active_session() {
    for disable in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (relay, _, resources) = spawn_local_relay_config(true).await;
        let source = Arc::new(new_owner(root.path(), resources.clone()).await);
        let receiver = Arc::new(admitted_peer(&source, root.path(), "receiver", resources).await);
        let (mut app, mut target) = live_tcp(&source, &receiver).await;
        let original_tcp = tcp_carrier(&source);
        let revision = grant_member_service(
            &source,
            Service::Clipboard,
            [receiver.status().await.node.node_id],
        )
        .await
        .unwrap();
        grant_member_service(
            &receiver,
            Service::Clipboard,
            [source.status().await.node.node_id],
        )
        .await
        .unwrap();
        let mut from =
            ClipboardCompanion::attach(source.clone(), root.path().join("source-ipc")).await;
        let mut to =
            ClipboardCompanion::attach(receiver.clone(), root.path().join("receiver-ipc")).await;
        source.sync_services(receiver.address()).await.unwrap();
        receiver.sync_services(source.address()).await.unwrap();

        let entry = install_plain_text(&from, &mut to).await;
        let clipboard = CompanionRemoteClipboardBridge::new(to.collab.conn().clone());
        let mut render = Box::pin(clipboard.render_format(entry, Format::PlainUtf8));
        let stream_id = tokio::time::timeout(TEARDOWN, async {
            loop {
                tokio::select! {
                    result = &mut render => panic!("render ended before reaching the source: {result:?}"),
                    message = from.messages.recv() => {
                        if let CollabControl::ClipboardReadRequest { revision, format, stream_id, .. } =
                            message.expect("source companion disconnected")
                        {
                            assert_eq!((revision, format), (1, Format::PlainUtf8));
                            break stream_id;
                        }
                    }
                }
            }
        }).await.expect("paste did not reach the source over member transport");

        let stalled_body = from
            .collab
            .conn()
            .open_outgoing_stream(
                stream_id,
                BinaryChannelKind::ClipboardChunk,
                ClipboardChunkSubkind::CompanionToService as u8,
            )
            .unwrap();

        // Hold the local source RPC open, so this paste has no path to natural
        // completion. The bound is below the clipboard operation's own timeout.
        tokio::time::timeout(Duration::from_secs(2), async {
            if disable {
                source.disable_clipboard().await.unwrap();
            } else {
                source
                    .set_service_rule(
                        source.status().await.node.node_id,
                        Service::Clipboard,
                        Some(revision),
                        ServiceRule::default(),
                    )
                    .await
                    .unwrap();
            }
            let (result, ()) = tokio::join!(
                &mut render,
                wait_for(TEARDOWN, "source clipboard read cancellation", || {
                    stalled_body.is_cancelled()
                }),
            );
            assert!(
                matches!(
                    result,
                    Err(ClipboardError::Denied
                        | ClipboardError::Gone
                        | ClipboardError::Transport
                        | ClipboardError::Stopped
                        | ClipboardError::Disabled
                        | ClipboardError::SourceUnavailable
                        | ClipboardError::Unavailable)
                ),
                "{result:?}"
            );
        })
        .await
        .unwrap_or_else(|_| {
            panic!("active clipboard render survived revocation, disable={disable}")
        });

        // The old delayed entry must reject even a new render, not just fail
        // the one whose transport was cut. Keep both local IPC attachments live.
        receiver.sync_services(source.address()).await.unwrap();
        let retry = tokio::time::timeout(
            Duration::from_secs(2),
            clipboard.render_format(entry, Format::PlainUtf8),
        )
        .await
        .unwrap();
        assert!(
            matches!(retry, Err(ClipboardError::Denied | ClipboardError::Gone))
                || disable && retry == Err(ClipboardError::Disabled),
            "unexpected retry outcome after clipboard revocation: {retry:?}",
        );
        let before = receiver.clipboard_status().await.unwrap();
        from.collab
            .conn()
            .send_control(CollabControl::ClipboardSnapshot {
                revision: 2,
                formats: vec![Format::HtmlFragment],
                owned: false,
            })
            .await
            .unwrap();
        if disable {
            assert_eq!(source.clipboard_status().await.unwrap()["enabled"], false);
        } else {
            tokio::time::timeout(Duration::from_secs(2), async {
                while source.clipboard_status().await.unwrap()["current_formats"]
                    != serde_json::json!(["html_fragment"])
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("source did not process the fresh clipboard revision");
        }
        let install = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let message = to
                    .messages
                    .recv()
                    .await
                    .expect("receiver companion disconnected");
                if matches!(
                    message,
                    CollabControl::ClipboardInstallDelayedRequest { .. }
                ) {
                    return message;
                }
            }
        })
        .await;
        assert!(
            install.is_err(),
            "fresh revoked clipboard publication reached the receiver"
        );
        let after = receiver.clipboard_status().await.unwrap();
        assert_eq!(after["received"], before["received"]);
        assert_eq!(after["installed"], before["installed"]);
        assert_eq!(source.clipboard_status().await.unwrap()["served"], 0);
        assert!(from.collab.conn().is_open() && to.collab.conn().is_open());
        assert_tcp_reply(&mut app, &mut target).await;
        assert_eq!(tcp_carrier(&source), original_tcp);

        drop(stalled_body);
        from.close().await;
        to.close().await;
        Arc::into_inner(receiver)
            .expect("receiver still owned")
            .close()
            .await
            .unwrap();
        Arc::into_inner(source)
            .expect("source still owned")
            .close()
            .await
            .unwrap();
        relay.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_teardown_preserves_a_live_clipboard_read_and_member_ping() {
    use super::notifications::{attach, cleared, post, show, subscribe};
    use miocube_native::windows_service::ClipboardPayloadRef;
    use miocube_types::notifications::NotificationCapabilityState;

    #[derive(Clone, Copy, Debug)]
    enum Stop {
        Revoke,
        Disable,
        TrayExit,
    }

    for stop in [Stop::Revoke, Stop::Disable, Stop::TrayExit] {
        let root = tempfile::tempdir().unwrap();
        let (relay, _, resources) = spawn_local_relay_config(true).await;
        let a = Arc::new(new_owner(root.path(), resources.clone()).await);
        let b = Arc::new(admitted_peer(&a, root.path(), "b", resources).await);
        let peer = b.status().await.node.node_id;
        grant_member_service(&a, Service::Clipboard, [peer])
            .await
            .unwrap();
        grant_member_service(&b, Service::Clipboard, [a.status().await.node.node_id])
            .await
            .unwrap();
        let mut from = ClipboardCompanion::attach(a.clone(), root.path().join("source-ipc")).await;
        let mut to = ClipboardCompanion::attach(b.clone(), root.path().join("receiver-ipc")).await;
        let source = attach(&a);
        let mut sink = attach(&b);
        a.enable_notifications().await.unwrap();
        let revision = grant_member_service(&a, Service::Notifications, [peer])
            .await
            .unwrap();
        a.sync_services(b.address()).await.unwrap();
        subscribe(&a, &b, &source, &sink).await;
        post(&source, 1, 1, "Before").await;
        let (item, _) = show(&mut sink).await;
        let entry = install_plain_text(&from, &mut to).await;
        let clipboard = CompanionRemoteClipboardBridge::new(to.collab.conn().clone());
        let keep_reading = async {
            let req_id = loop {
                if let CollabControl::ClipboardReadRequest {
                    req_id,
                    revision: 1,
                    format: Format::PlainUtf8,
                    ..
                } = from.messages.recv().await.unwrap()
                {
                    break req_id;
                }
            };
            match stop {
                Stop::Revoke => a
                    .set_local_service_peer_rule(Service::Notifications, peer, false)
                    .await
                    .unwrap(),
                Stop::Disable => a.disable_notifications().await.unwrap(),
                Stop::TrayExit => a.notifications().suspend_for_tray_exit().await,
            }
            assert_eq!(a.notification_status().active_subscriptions, 0);
            assert_eq!(
                a.notification_status().enabled,
                !matches!(stop, Stop::Disable)
            );
            cleared(&mut sink, &item).await;
            assert_eq!(b.notification_status().visible_cards, 0);
            assert_eq!(b.notification_status().active_subscriptions, 0);
            from.collab
                .conn()
                .send_control(CollabControl::ClipboardReadResponse {
                    req_id,
                    result: Ok(ClipboardPayloadRef::Inline {
                        data: b"continued".to_vec(),
                    }),
                })
                .await
                .unwrap();
        };
        let (data, ()) = tokio::time::timeout(TEARDOWN, async {
            tokio::join!(
                clipboard.render_format(entry, Format::PlainUtf8),
                keep_reading
            )
        })
        .await
        .unwrap_or_else(|_| panic!("notification teardown stalled: {stop:?}"));
        assert_eq!(data.unwrap(), b"continued");
        assert_eq!(b.ping(a.address()).await.unwrap()["reply"], "PONG");
        if matches!(stop, Stop::TrayExit) {
            assert!(source.events.is_closed());
            assert_eq!(
                a.notification_status().capture,
                NotificationCapabilityState::Suspended
            );
            assert!(a.notifications().attach_bridge().events.is_closed());
            assert_eq!(
                a.service_rule_status(Service::Notifications)
                    .await
                    .unwrap()
                    .revision,
                Some(revision)
            );
            a.notifications().restore_after_tray_exit();
            let fresh = attach(&a);
            subscribe(&a, &b, &fresh, &sink).await;
            post(&fresh, 1, 1, "After").await;
            let (after, _) = show(&mut sink).await;
            assert_ne!(after.epoch, item.epoch);
            assert_eq!(after.card.preview.as_deref(), Some("After"));
        }
        from.close().await;
        to.close().await;
        Arc::into_inner(b).unwrap().close().await.unwrap();
        Arc::into_inner(a).unwrap().close().await.unwrap();
        relay.shutdown().await.unwrap();
    }
}

type FrameFeed = mpsc::Sender<io::Result<HostStreamItem>>;

struct VideoFeed {
    sessions: mpsc::UnboundedSender<FrameFeed>,
}

impl VideoFeed {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<FrameFeed>) {
        let (sessions, started) = mpsc::unbounded_channel();
        (Arc::new(Self { sessions }), started)
    }
}

pub(super) async fn enable_notification_click_target(source: &NativeClient, peer: &NativeClient) {
    grant_member_service(
        source,
        Service::DesktopStream,
        [peer.status().await.node.node_id],
    )
    .await
    .unwrap();
    let (host, _sessions) = VideoFeed::new();
    source
        .set_desktop_stream_host_enabled(true, Some(host))
        .await
        .unwrap();
    peer.sync_services(source.address()).await.unwrap();
}

fn frame(sequence: u64) -> io::Result<HostStreamItem> {
    Ok(HostStreamItem::Frame(Frame {
        sequence,
        capture_us: sequence * 16_000,
        random_access: true,
        data: vec![0x0a, 1, 4, 0x32, 1, 0x10],
    }))
}

impl DesktopStreamHost for VideoFeed {
    fn serve(
        &self,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let (send, receive) = mpsc::channel(4);
            send.send(frame(1)).await.map_err(io::Error::other)?;
            self.sessions
                .send(send)
                .map_err(|_| io::Error::other("test viewer dropped"))?;
            session
                .serve_capture(
                    VerifiedCapture::fixture(Codec::Av1, 1920, 1080, None),
                    receive,
                    None,
                    |_| Ok(()),
                )
                .await
        })
    }
}

async fn open_video(
    provider: &NativeClient,
    consumer: &NativeClient,
    started: &mut mpsc::UnboundedReceiver<FrameFeed>,
) -> (Viewer, FrameFeed) {
    consumer.sync_services(provider.address()).await.unwrap();
    let mut viewer = consumer
        .open_desktop_stream_at(provider.address(), Codec::Av1)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(START, viewer.next())
            .await
            .unwrap()
            .unwrap()
            .sequence,
        1
    );
    let feed = tokio::time::timeout(START, started.recv())
        .await
        .unwrap()
        .unwrap();
    (viewer, feed)
}

async fn assert_video_denied(provider: &NativeClient, consumer: &NativeClient) {
    let result = tokio::time::timeout(
        TEARDOWN,
        consumer.open_desktop_stream_at(provider.address(), Codec::Av1),
    )
    .await
    .expect("fresh Desktop Stream open got no decision");
    let Err(error) = result else {
        panic!("fresh Desktop Stream viewer was admitted");
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::PermissionDenied),
        "unexpected fresh Desktop Stream failure: {error}",
    );
}

async fn assert_video_closed(viewer: &mut Viewer, feed: &FrameFeed) {
    let (video, ()) = tokio::join!(viewer.next(), feed.closed());
    assert!(video.is_err());
}

async fn assert_video_frame(viewer: &mut Viewer, feed: &FrameFeed, sequence: u64) {
    tokio::time::timeout(TEARDOWN, async {
        feed.send(frame(sequence)).await.unwrap();
        assert_eq!(viewer.next().await.unwrap().sequence, sequence);
    })
    .await
    .expect("original Desktop Stream stopped delivering frames");
}

fn web_request(listener: &TcpListener) -> WebRequest {
    WebRequest {
        url: format!("http://{}/", listener.local_addr().unwrap()),
        method: "GET".into(),
        headers: vec![],
        body: vec![],
    }
}

async fn open_http(
    provider: &NativeClient,
    consumer: &NativeClient,
    listener: &TcpListener,
) -> (String, TcpStream) {
    // Keep a finite HTTP body in flight, with the original target socket in
    // this fixture's hands so that its EOF and later continuation are observable.
    let job = consumer
        .begin_web_response(provider.address(), web_request(listener))
        .await
        .unwrap();
    let id = job["id"].as_str().unwrap().to_owned();
    let (mut socket, _) = tokio::time::timeout(START, listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut headers = Vec::new();
    tokio::time::timeout(START, async {
        while !headers.ends_with(b"\r\n\r\n") {
            assert!(headers.len() < 8192);
            headers.push(socket.read_u8().await.unwrap());
        }
    })
    .await
    .unwrap();
    assert!(headers.starts_with(b"GET / HTTP/1.1\r\n"));
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nlive")
        .await
        .unwrap();
    let head = web_event(consumer, &id, START).await;
    assert_eq!(head["type"], "head");
    assert_eq!(head["response"]["status"], 200);
    assert_eq!(web_event(consumer, &id, START).await["body"], "bGl2ZQ==");
    (id, socket)
}

async fn assert_web_denied(provider: &NativeClient, consumer: &NativeClient, target: &TcpListener) {
    tokio::time::timeout(TEARDOWN, async {
        let job = consumer
            .begin_web_response(provider.address(), web_request(target))
            .await
            .unwrap();
        assert_eq!(
            web_event(consumer, job["id"].as_str().unwrap(), TEARDOWN).await["type"],
            "failed"
        );
    })
    .await
    .expect("fresh Web open got no denial");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), target.accept())
            .await
            .is_err(),
        "fresh revoked Web request reached the origin",
    );
}

async fn web_event(consumer: &NativeClient, id: &str, budget: Duration) -> serde_json::Value {
    tokio::time::timeout(budget, async {
        loop {
            let result = consumer.read_web_response(id).await.unwrap();
            if result["pending"] == false {
                return result["event"].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Web response event did not arrive")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_and_desktop_stream_disable_and_strong_remove_tear_down_only_targeted_sessions() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let owner = new_owner(root.path(), resources.clone()).await;
    let a = admitted_peer(&owner, root.path(), "a", resources.clone()).await;
    let b = admitted_peer(&owner, root.path(), "b", resources).await;
    owner.sync_services(a.address()).await.unwrap();
    owner.sync_services(b.address()).await.unwrap();

    let owner_id = owner.status().await.node.node_id;
    let a_id = a.status().await.node.node_id;
    let (mut a_app, mut a_target) = live_tcp(&owner, &a).await;
    let (mut b_app, mut b_target) = live_tcp(&b, &owner).await;
    let original_a_tcp = tcp_carrier(&a);
    let original_b_tcp = tcp_carrier(&b);

    let video_revision = grant_member_service(&owner, Service::DesktopStream, [a_id])
        .await
        .unwrap();
    let (a_host, mut a_started) = VideoFeed::new();
    owner
        .set_desktop_stream_host_enabled(true, Some(a_host))
        .await
        .unwrap();
    let (mut old_view, old_feed) = open_video(&owner, &a, &mut a_started).await;
    // A native provider supports one live viewer. Use B's provider for the
    // unaffected session so both viewer sessions actually overlap.
    grant_member_service(&b, Service::DesktopStream, [owner_id])
        .await
        .unwrap();
    let (b_host, mut b_started) = VideoFeed::new();
    b.set_desktop_stream_host_enabled(true, Some(b_host))
        .await
        .unwrap();
    let (mut b_view, b_feed) = open_video(&b, &owner, &mut b_started).await;

    let denied_video_revision = tokio::time::timeout(TEARDOWN, async {
        let revision = owner
            .set_service_rule(
                owner_id,
                Service::DesktopStream,
                Some(video_revision),
                ServiceRule::default(),
            )
            .await
            .unwrap();
        assert_video_closed(&mut old_view, &old_feed).await;
        revision
    })
    .await
    .expect("Desktop Stream ACL revoke must close the original viewer and host feed");
    assert!(owner.desktop_stream_status().host_ready);
    assert_video_denied(&owner, &a).await;
    assert!(matches!(
        a_started.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_tcp_reply(&mut a_app, &mut a_target).await;
    assert_eq!(tcp_carrier(&a), original_a_tcp);
    owner
        .set_service_rule(
            owner_id,
            Service::DesktopStream,
            Some(denied_video_revision),
            ServiceRule {
                allowed: [a_id].into_iter().collect(),
                ..ServiceRule::default()
            },
        )
        .await
        .unwrap();
    let (mut a_view, a_feed) = open_video(&owner, &a, &mut a_started).await;

    let inbound = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let outbound = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let inbound_url = web_request(&inbound).url;
    let outbound_url = web_request(&outbound).url;
    let web_revision = grant_member_service(&owner, Service::Web, [a_id])
        .await
        .unwrap();
    grant_member_service(&b, Service::Web, [owner_id])
        .await
        .unwrap();
    owner
        .enable_web(vec![inbound_url.clone()], vec![])
        .await
        .unwrap();
    b.enable_web(vec![outbound_url], vec![]).await.unwrap();
    a.sync_services(owner.address()).await.unwrap();
    owner.sync_services(b.address()).await.unwrap();

    for disable in [false, true] {
        let (out_id, mut out_socket) = open_http(&b, &owner, &outbound).await;
        let (old_id, mut old_socket) = open_http(&owner, &a, &inbound).await;
        let denied_web_revision = tokio::time::timeout(TEARDOWN, async {
            let revision = if disable {
                owner.disable_web().await.unwrap();
                None
            } else {
                Some(
                    owner
                        .set_service_rule(
                            owner_id,
                            Service::Web,
                            Some(web_revision),
                            ServiceRule::default(),
                        )
                        .await
                        .unwrap(),
                )
            };
            let ((), event) = tokio::join!(
                assert_tcp_closed(&mut old_socket),
                web_event(&a, &old_id, TEARDOWN)
            );
            assert_eq!(event["type"], "failed");
            wait_for(TEARDOWN, "only the outbound Web flow to remain", || {
                owner.web_status()["active_flows"] == 1
            })
            .await;
            revision
        })
        .await
        .unwrap_or_else(|_| {
            panic!("Web teardown did not close the inbound provider flow, disable={disable}")
        });
        assert_eq!(owner.web_status()["enabled"], !disable);
        assert_eq!(owner.web_status()["active_flows"], 1);
        assert_web_denied(&owner, &a, &inbound).await;
        assert_tcp_reply(&mut a_app, &mut a_target).await;
        assert_eq!(tcp_carrier(&a), original_a_tcp);
        // Keep the original outbound request running across the policy change.
        out_socket.write_all(b"more").await.unwrap();
        assert_eq!(
            web_event(&owner, &out_id, TEARDOWN).await["body"],
            "bW9yZQ=="
        );
        assert_eq!(
            web_event(&owner, &out_id, TEARDOWN).await["type"],
            "finished"
        );

        if disable {
            owner
                .enable_web(vec![inbound_url.clone()], vec![])
                .await
                .unwrap();
        } else {
            owner
                .set_service_rule(
                    owner_id,
                    Service::Web,
                    denied_web_revision,
                    ServiceRule {
                        allowed: [a_id].into_iter().collect(),
                        ..ServiceRule::default()
                    },
                )
                .await
                .unwrap();
        }
        a.sync_services(owner.address()).await.unwrap();
    }

    let (b_id, mut b_socket) = open_http(&b, &owner, &outbound).await;
    let (a_web, mut a_socket) = open_http(&owner, &a, &inbound).await;
    let proposal = owner
        .propose_device_operation(DeviceAction::RemoveMember, a_id)
        .await
        .unwrap();
    let operation: DeviceOperation = serde_json::from_value(proposal["operation"].clone()).unwrap();
    // Prove these exact handles still carry traffic at the removal boundary.
    tokio::join!(
        assert_tcp_reply(&mut a_app, &mut a_target),
        assert_video_frame(&mut a_view, &a_feed, 2),
    );
    assert_eq!(tcp_carrier(&a), original_a_tcp);
    tokio::time::timeout(TEARDOWN, async {
        let executed = owner.execute_device_operation(operation.id).await.unwrap();
        assert_eq!(executed["effective_locally"], true);
        let (_, _, _, web, ()) = tokio::join!(
            assert_tcp_closed(&mut a_socket),
            assert_tcp_closed(&mut a_app),
            assert_tcp_closed(&mut a_target),
            web_event(&a, &a_web, TEARDOWN),
            assert_video_closed(&mut a_view, &a_feed),
        );
        assert_eq!(web["type"], "failed");
    })
    .await
    .expect("StrongRemove must close A's original Web, Desktop Stream and TCP streams");
    assert!(
        tokio::time::timeout(TEARDOWN, a.ping(owner.address()))
            .await
            .unwrap()
            .is_err()
    );

    b_socket.write_all(b"kept").await.unwrap();
    assert_eq!(web_event(&owner, &b_id, TEARDOWN).await["body"], "a2VwdA==");
    assert_eq!(web_event(&owner, &b_id, TEARDOWN).await["type"], "finished");
    assert_video_frame(&mut b_view, &b_feed, 2).await;
    assert_tcp_reply(&mut b_app, &mut b_target).await;
    assert_eq!(tcp_carrier(&b), original_b_tcp);
    tokio::time::timeout(TEARDOWN, async {
        b.set_desktop_stream_host_enabled(false, None)
            .await
            .unwrap();
        assert_video_closed(&mut b_view, &b_feed).await;
    })
    .await
    .expect("local Desktop Stream disable must stop the live B session and host feed");
    assert_video_denied(&b, &owner).await;
    assert_tcp_reply(&mut b_app, &mut b_target).await;
    assert_eq!(tcp_carrier(&b), original_b_tcp);
    assert!(owner.ping(b.address()).await.is_ok());

    a.close().await.unwrap();
    b.close().await.unwrap();
    owner.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

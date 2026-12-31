//! Exercise the shipped binary against a real LocalAPI host and two loopback members.

use std::{
    fs, io,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
use miocube_native::windows_service::scm::StandaloneCliPipe;
use miocube_native::{
    forwarding::{Protocol, ServeRule},
    local_api::{LocalApiConnectionContext, LocalApiServer},
    local_frame::{FrameFault, LeaseRegistry, read_raw_frame, write_raw_frame},
    manual_admission::AdmissionStage,
    native_client::{ClientError, NativeClient},
    resources::{ResourceConfig, ResourceTable},
    service_policy::{ServiceRule, now},
};
use miocube_types::{
    NodeId,
    host_ipc::{
        LocalApiAccessTier, LocalApiEvent, LocalApiForwardEntryDto, LocalApiHostMode,
        LocalApiResponse, LocalApiServerMessage,
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, duplex},
    net::{TcpListener, TcpStream, UdpSocket},
    process::{Child, Command},
    task::JoinHandle,
    time::timeout,
};

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const BIND: &str = "127.0.0.1:0";

#[cfg(unix)]
type Connection = tokio::net::UnixStream;
#[cfg(windows)]
type Connection = tokio::net::windows::named_pipe::NamedPipeServer;

struct Profile(PathBuf);

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Host {
    server: LocalApiServer,
    leases: LeaseRegistry,
    dir: PathBuf,
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(windows)]
    listener: StandaloneCliPipe,
}

#[derive(serde::Deserialize)]
struct Notice {
    event: String,
    message: String,
    entry: LocalApiForwardEntryDto,
}

impl Host {
    async fn launch(&mut self, json: bool, args: &[&str]) -> io::Result<(Child, Connection)> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_miocube"));
        command.arg("--data-dir").arg(&self.dir);
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
        if json {
            command.arg("--json");
        }
        let child = command
            .arg("forward")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        #[cfg(unix)]
        let (stream, _) = self.listener.accept().await?;
        #[cfg(windows)]
        let stream = self.listener.accept().await?;
        Ok((child, stream))
    }

    fn serve(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
    ) -> JoinHandle<Result<(), FrameFault>> {
        let server = self.server.clone();
        tokio::spawn(async move {
            server
                .serve_stream(
                    stream,
                    |_| {
                        Ok(LocalApiConnectionContext {
                            tier: LocalApiAccessTier::Operator,
                            caller_id: "forward-test".into(),
                            transport_label: "local".into(),
                        })
                    },
                    Default::default(),
                )
                .await
        })
    }

    async fn list(&mut self) -> Result<Vec<LocalApiForwardEntryDto>, ClientError> {
        let (child, stream) = self.launch(true, &["ls"]).await?;
        let serving = self.serve(stream);
        let output = child.wait_with_output().await?;
        assert!(output.status.success(), "{output:?}");
        serving.await??;
        let LocalApiResponse::Forwards { entries } = serde_json::from_slice(&output.stdout)? else {
            panic!("unexpected forward ls output: {output:?}");
        };
        Ok(entries)
    }

    async fn exercise(
        &mut self,
        peer: NodeId,
        target: &Target,
        json: bool,
    ) -> Result<(), ClientError> {
        let protocol = target.protocol();
        let remote = target.address()?.to_string();
        let selector = peer.to_string();
        let args = [selector.as_str(), BIND, &remote, "--proto", protocol];
        let (mut child, stream) = self.launch(json, &args).await?;
        let serving = self.serve(stream);
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let line = stderr.next_line().await?.expect("missing forward notice");

        let (message, reported) = if json {
            let notice: Notice = serde_json::from_str(&line)?;
            assert_eq!(notice.event, "notice");
            (notice.message, Some(notice.entry))
        } else {
            (line, None)
        };
        let address: SocketAddr = message.split_whitespace().nth(2).unwrap().parse()?;
        assert_eq!(address.ip(), LOOPBACK);
        assert_ne!(address.port(), 0);
        assert_eq!(
            message,
            format!("Forwarding {protocol} {address} to {peer} {remote}. Press Ctrl+C to stop.")
        );
        let entries = self.list().await?;
        let [entry] = entries.as_slice() else {
            panic!("expected one live listener, got {entries:?}");
        };
        assert_eq!(entry.peer, peer);
        assert_eq!(entry.protocol, protocol);
        assert_eq!(entry.target, remote);
        assert_eq!(entry.bind_addr, address.to_string());
        if let Some(reported) = reported {
            assert_eq!(&reported, entry);
        }
        assert_eq!(self.leases.total_lease_count(), 1);
        target.round_trip(address).await?;

        interrupt(child.id().unwrap())?;
        let output = timeout(Duration::from_secs(10), child.wait_with_output()).await??;
        assert!(output.status.success(), "{output:?}");
        // No polling or waiting on the host: CLI success must mean the socket is free.
        target.rebind(address).await?;
        assert_eq!(self.leases.total_lease_count(), 0);
        serving.await??;
        if json {
            let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(result["status"], "ok");
        } else {
            assert_eq!(
                std::str::from_utf8(&output.stdout)?.trim(),
                "Forward closed."
            );
        }
        assert!(self.list().await?.is_empty());
        Ok(())
    }

    async fn failed_listener(
        &mut self,
        peer: NodeId,
        remote: SocketAddr,
    ) -> Result<(), ClientError> {
        use miocube_types::host_ipc::{LocalApiErrorCode, frame::FrameKind};

        let (mut child, mut stream) = self
            .launch(true, &[&peer.to_string(), BIND, &remote.to_string()])
            .await?;
        let (mut relay, host) = duplex(8192);
        let serving = self.serve(host);
        let (kind, request) = read_raw_frame(&mut stream).await?;
        write_raw_frame(&mut relay, kind, &request).await?;
        let (kind, event) = read_raw_frame(&mut relay).await?;
        let LocalApiServerMessage::Event {
            event: LocalApiEvent::StreamOpened { stream_id, .. },
        } = serde_json::from_slice(&event)?
        else {
            panic!("missing listener event");
        };
        write_raw_frame(&mut stream, kind, &event).await?;
        let (kind, reply) = read_raw_frame(&mut relay).await?;
        write_raw_frame(&mut stream, kind, &reply).await?;
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let notice: Notice = serde_json::from_str(&lines.next_line().await?.unwrap())?;

        // The target socket is closed. A failed flow must not close the listener,
        // though the host may record `last_error` for the ended flow.
        let mut client = TcpStream::connect(&notice.entry.bind_addr).await?;
        assert!(matches!(client.read(&mut [0]).await, Ok(0) | Err(_)));
        let mut listed = self.list().await?;
        assert_eq!(listed.len(), 1);
        assert!(
            matches!(listed[0].last_error.as_deref(), None | Some("forward_flow_ended")),
            "unexpected listener last_error: {:?}",
            listed[0].last_error
        );
        listed[0].last_error = notice.entry.last_error.clone();
        assert_eq!(listed, [notice.entry]);
        assert!(child.try_wait()?.is_none());

        // Inject the host's accept-failure result at the MCIP boundary.
        let closed = LocalApiServerMessage::Event {
            event: LocalApiEvent::StreamClosed {
                stream_id,
                error: Some(LocalApiErrorCode::Internal),
                exit_code: None,
            },
        };
        write_raw_frame(
            &mut stream,
            FrameKind::ControlJson,
            &serde_json::to_vec(&closed)?,
        )
        .await?;
        let output = child.wait_with_output().await?;
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error: serde_json::Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
        assert_eq!(error["code"], "internal");
        drop(relay);
        serving.await??;
        assert!(self.list().await?.is_empty());
        Ok(())
    }

    async fn lose_reply(&mut self, peer: NodeId, target: &Target) -> Result<(), ClientError> {
        let (child, mut stream) = self
            .launch(
                true,
                &[&peer.to_string(), BIND, &target.address()?.to_string()],
            )
            .await?;
        // Relay the real request and lifecycle event. A one-byte buffer keeps the
        // host blocked in the open response until we break its write below.
        let (mut proxy, host) = duplex(1);
        let serving = self.serve(host);
        let (kind, request) = read_raw_frame(&mut stream).await?;
        write_raw_frame(&mut proxy, kind, &request).await?;
        let (kind, event) = read_raw_frame(&mut proxy).await?;
        assert!(matches!(
            serde_json::from_slice::<LocalApiServerMessage>(&event)?,
            LocalApiServerMessage::Event {
                event: LocalApiEvent::StreamOpened { .. }
            }
        ));
        write_raw_frame(&mut stream, kind, &event).await?;
        proxy.read_u8().await?;
        let entries = self.list().await?;
        assert_eq!(entries.len(), 1);
        let address = entries[0].bind_addr.parse::<SocketAddr>()?;
        assert_ne!(address.port(), 0);
        drop(proxy);
        drop(stream);
        assert!(matches!(serving.await?, Err(FrameFault::Io(_))));
        let output = child.wait_with_output().await?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(error["status"], "error");
        assert_eq!(self.leases.total_lease_count(), 0);
        target.rebind(address).await?;
        assert!(self.list().await?.is_empty());
        Ok(())
    }
}

#[cfg(unix)]
fn interrupt(pid: u32) -> io::Result<()> {
    // SAFETY: target only the running CLI child, never the test's process group.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn interrupt(pid: u32) -> io::Result<()> {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};

    // SAFETY: Ctrl+Break can target only the CLI's new process group.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

enum Target {
    Tcp(TcpListener),
    Udp(UdpSocket),
}

impl Target {
    fn protocol(&self) -> &'static str {
        match self {
            Self::Tcp(_) => "tcp",
            Self::Udp(_) => "udp",
        }
    }

    fn address(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Tcp(listener) => listener.local_addr(),
            Self::Udp(socket) => socket.local_addr(),
        }
    }

    async fn round_trip(&self, address: SocketAddr) -> io::Result<()> {
        let request = b"through the listener";
        let reply = b"from the target";
        let mut bytes = [0; 64];
        match self {
            Self::Tcp(listener) => {
                let mut client = TcpStream::connect(address).await?;
                client.write_all(request).await?;
                let (mut server, _) = listener.accept().await?;
                server.read_exact(&mut bytes[..request.len()]).await?;
                assert_eq!(&bytes[..request.len()], request);
                server.write_all(reply).await?;
                client.read_exact(&mut bytes[..reply.len()]).await?;
                assert_eq!(&bytes[..reply.len()], reply);
                // The client initiates close so TIME_WAIT is not on the listener port.
                client.shutdown().await?;
                assert_eq!(server.read(&mut bytes).await?, 0);
            }
            Self::Udp(socket) => {
                let client = UdpSocket::bind(BIND).await?;
                client.connect(address).await?;
                client.send(request).await?;
                let (n, source) = socket.recv_from(&mut bytes).await?;
                assert_eq!(&bytes[..n], request);
                socket.send_to(reply, source).await?;
                let n = client.recv(&mut bytes).await?;
                assert_eq!(&bytes[..n], reply);
            }
        }
        Ok(())
    }

    async fn rebind(&self, address: SocketAddr) -> io::Result<()> {
        match self {
            Self::Tcp(_) => drop(TcpListener::bind(address).await?),
            Self::Udp(_) => drop(UdpSocket::bind(address).await?),
        }
        Ok(())
    }
}

async fn members() -> Result<(Profile, NativeClient, NativeClient), ClientError> {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let name = format!("miocube-forward-{}-{nonce}", std::process::id());
    let dir = std::env::temp_dir().join(&name);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    let root = Profile(dir);
    let config = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![],
    });
    let provider =
        NativeClient::create_with_resources(root.0.join("provider"), LOOPBACK, config.clone())
            .await?;
    provider
        .export_recovery_card_to(root.0.join("card"), Some("test-passphrase"))
        .await?;
    provider.acknowledge_recovery_saved().await?;
    let invitation = provider.issue_precode(now() + 300, Some(1)).await?;
    let consumer =
        NativeClient::join_with_resources(root.0.join("node"), &invitation, LOOPBACK, config)
            .await?;
    assert_eq!(
        consumer.request_admission(&invitation).await?,
        AdmissionStage::Complete
    );
    provider.sync_services(consumer.address()).await?;
    Ok((root, provider, consumer))
}

fn serve_consumer(root: &Profile, consumer: NativeClient) -> Result<Host, ClientError> {
    let leases = LeaseRegistry::new();
    Ok(Host {
        server: LocalApiServer::with_client(
            Arc::new(consumer),
            root.0.clone(),
            LocalApiHostMode::Standalone,
            None,
            leases.clone(),
        ),
        leases,
        dir: root.0.clone(),
        #[cfg(unix)]
        listener: tokio::net::UnixListener::bind(miocube_types::host_ipc::default_socket_path(
            &root.0,
        ))?,
        #[cfg(windows)]
        listener: StandaloneCliPipe::bind(Some(
            &miocube_types::profile_key::profile_key_for_path(
                &root.0,
                root.0.file_name().unwrap().to_str().unwrap(),
                true,
            ),
        ))?,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreground_forward_reports_the_live_listener() -> Result<(), ClientError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{AllocConsole, GetConsoleProcessList};

        // Some test runners have no console for the CLI to inherit.
        let mut pid = 0;
        // SAFETY: the buffer holds one PID. Allocate only when detached.
        if unsafe { GetConsoleProcessList(&mut pid, 1) } == 0 && unsafe { AllocConsole() } == 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    let (root, provider, consumer) = members().await?;
    let peer = NodeId::from_bytes(*provider.address().id.as_bytes());
    let member = consumer.status().await.node.node_id;
    let targets = [
        Target::Tcp(TcpListener::bind(BIND).await?),
        Target::Udp(UdpSocket::bind(BIND).await?),
    ];
    let mut whitelist = provider.serve_whitelist();
    for target in &targets {
        let protocol = match target {
            Target::Tcp(_) => Protocol::Tcp,
            Target::Udp(_) => Protocol::Udp,
        };
        provider
            .set_service_rule(
                provider.status().await.node.node_id,
                protocol.service(),
                None,
                ServiceRule {
                    allowed: [member].into_iter().collect(),
                    ..Default::default()
                },
            )
            .await?;
        let address = target.address()?;
        let mut rule = ServeRule::new(
            target.protocol().into(),
            address.to_string(),
            address,
            protocol.into(),
        );
        rule.enabled = true;
        rule.allowed_peers.insert(member);
        whitelist.add(rule)?;
    }
    provider.set_serve_whitelist(whitelist).await?;
    provider
        .enable_forwarding(Protocol::Tcp, vec![targets[0].address()?])
        .await?;
    provider
        .enable_forwarding(Protocol::Udp, vec![targets[1].address()?])
        .await?;
    consumer.sync_services(provider.address()).await?;
    consumer.ping(provider.address()).await?;

    let mut host = serve_consumer(&root, consumer)?;
    for target in &targets {
        for json in [false, true] {
            timeout(Duration::from_secs(30), host.exercise(peer, target, json)).await??;
        }
    }
    timeout(Duration::from_secs(15), host.lose_reply(peer, &targets[0])).await??;
    let closed = targets[0].address()?;
    drop(targets);
    timeout(Duration::from_secs(30), host.failed_listener(peer, closed)).await??;
    host.server.shutdown().await;
    provider.close().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_progress_and_workspace_handoff() -> Result<(), ClientError> {
    use miocube_native::{service_policy::Service, terminal::TerminalProvider};

    let (root, provider, consumer) = members().await?;
    provider
        .set_service_rule(
            provider.status().await.node.node_id,
            Service::Terminal,
            None,
            ServiceRule {
                allowed: [consumer.status().await.node.node_id].into_iter().collect(),
                ..Default::default()
            },
        )
        .await?;
    provider
        .enable_terminal(TerminalProvider {
            directory: root.0.join("terminal").to_str().unwrap().into(),
            distribution: None,
        })
        .await?;
    consumer.sync_services(provider.address()).await?;
    consumer.ping(provider.address()).await?;
    let peer = NodeId::from_bytes(*provider.address().id.as_bytes()).to_string();
    let host = serve_consumer(&root, consumer)?;
    let launch = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_miocube"))
            .arg("--data-dir")
            .arg(&root.0)
            .args(["ssh", &peer])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    };
    let exercise = async {
        let mut command = launch(&["--", "sh", "-c", "cat; exit 7"])?;
        let serving = host.serve(host.listener.accept().await?.0);
        for bytes in [b"a".as_slice(), b"bc"] {
            command.stdin.as_mut().unwrap().write_all(bytes).await?;
            let mut echo = vec![0; bytes.len()];
            command
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut echo)
                .await?;
            assert_eq!(echo, bytes);
        }
        drop(command.stdin.take());
        let output = command.wait_with_output().await?;
        assert_eq!(output.status.code(), Some(7));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        serving.await??;

        let mut shells = vec![];
        for value in ["red", "blue"] {
            let child = launch(&[])?;
            let serving = host.serve(host.listener.accept().await?.0);
            shells.push((child, serving, value));
        }
        let mut retained = vec![];
        for (mut child, serving, value) in shells {
            let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
            let line = lines.next_line().await?.unwrap();
            let name = line
                .strip_prefix("Workspace: ")
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap();
            miocube_core::terminal::validate_workspace(name)?;
            let input = format!("colour={value}; printf 'set:%s' \"$colour\"\n");
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(input.as_bytes())
                .await?;
            wait_for_text(&mut child, &format!("set:{value}")).await?;
            interrupt(child.id().unwrap())?;
            child.wait().await?;
            serving.await??;
            retained.push((name.to_owned(), value));
        }
        assert_ne!(retained[0].0, retained[1].0);
        for (name, value) in retained.into_iter().rev() {
            let mut child = launch(&["--workspace", &name])?;
            let serving = host.serve(host.listener.accept().await?.0);
            let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
            assert!(
                lines
                    .next_line()
                    .await?
                    .unwrap()
                    .starts_with(&format!("Workspace: {name} "))
            );
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"printf 'read:%s' \"$colour\"\n")
                .await?;
            wait_for_text(&mut child, &format!("read:{value}")).await?;
            interrupt(child.id().unwrap())?;
            child.wait().await?;
            serving.await??;
        }
        Ok::<(), ClientError>(())
    };
    let result = timeout(Duration::from_secs(60), exercise).await;
    host.server.shutdown().await;
    provider.close().await?;
    result?
}

#[cfg(target_os = "linux")]
async fn wait_for_text(child: &mut Child, needle: &str) -> io::Result<()> {
    let output = child.stdout.as_mut().unwrap();
    let mut bytes = vec![];
    while bytes.len() < 128 * 1024 {
        bytes.push(output.read_u8().await?);
        if bytes.ends_with(needle.as_bytes()) {
            return Ok(());
        }
    }
    Err(io::Error::other("missing shell output"))
}

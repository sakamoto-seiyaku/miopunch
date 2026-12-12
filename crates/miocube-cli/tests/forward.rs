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
    consumer.sync_services(provider.address()).await?;
    consumer.ping(provider.address()).await?;

    let leases = LeaseRegistry::new();
    let mut host = Host {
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
            &miocube_types::profile_key::profile_key_for_path(&root.0, &name, true),
        ))?,
    };
    for target in &targets {
        for json in [false, true] {
            timeout(Duration::from_secs(30), host.exercise(peer, target, json)).await??;
        }
    }
    timeout(Duration::from_secs(15), host.lose_reply(peer, &targets[0])).await??;
    host.server.shutdown().await;
    provider.close().await?;
    Ok(())
}

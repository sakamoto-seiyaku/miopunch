use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::{Child, Command},
    sync::oneshot,
    task::JoinHandle,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

struct Server {
    child: Child,
    stderr: JoinHandle<std::io::Result<Vec<u8>>>,
    stdout: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stdout.abort();
        self.stderr.abort();
    }
}

impl Server {
    async fn stop(mut self) {
        tokio::time::timeout(PROBE_TIMEOUT, self.child.kill())
            .await
            .expect("probe server did not stop before deadline")
            .expect("stop probe server");
    }

    async fn finish(mut self) -> (ExitStatus, Vec<u8>) {
        tokio::time::timeout(PROBE_TIMEOUT, async {
            let status = self.child.wait().await.expect("wait for probe server");
            let stderr = (&mut self.stderr)
                .await
                .expect("join probe stderr reader")
                .expect("read probe stderr");
            (status, stderr)
        })
        .await
        .expect("probe server did not exit before deadline")
    }
}

async fn drain_probe_stdout(
    stdout: impl AsyncRead + Unpin,
    ready: oneshot::Sender<std::io::Result<String>>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let result = reader.read_line(&mut line).await;
    let _ = ready.send(result.map(|_| line));
    let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
}

async fn probe_output(command: &mut Command) -> Output {
    command.kill_on_drop(true);
    tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .expect("probe command did not exit before deadline")
        .expect("collect probe command output")
}

async fn start_server(mode: &str, data_dir: &std::path::Path) -> (Server, String, String) {
    start_server_on(mode, data_dir, None).await
}

async fn start_server_on(
    mode: &str,
    data_dir: &std::path::Path,
    bind_ip: Option<&str>,
) -> (Server, String, String) {
    // Inherit the shard process group: kill_on_drop cannot run if libtest is killed.
    let mut child = Command::new(test_cli::executable())
        .args(["serve", mode])
        .arg(data_dir)
        .args(bind_ip)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().expect("piped probe stderr");
    let stdout = child.stdout.take().expect("piped probe stdout");
    let (ready, readiness) = oneshot::channel();
    let server = Server {
        child,
        stderr: tokio::spawn(async move {
            let mut captured = Vec::new();
            stderr.read_to_end(&mut captured).await?;
            Ok(captured)
        }),
        stdout: tokio::spawn(drain_probe_stdout(stdout, ready)),
    };
    let line = tokio::time::timeout(Duration::from_secs(15), readiness)
        .await
        .expect("probe server readiness deadline")
        .expect("probe stdout reader stopped")
        .expect("read probe server readiness");
    let fields: Vec<_> = line.trim().split(' ').collect();
    assert_eq!(fields.len(), 3, "server readiness: {line:?}");
    assert_eq!(fields[0], "READY");
    (server, fields[1].into(), fields[2].into())
}

#[tokio::test]
async fn wrapped_probe_accepts_a_wildcard_bind_for_a_lan_peer() {
    let root = tempfile::tempdir().unwrap();
    let (_server, server_id, address) =
        start_server_on("wrapped", &root.path().join("server"), Some("0.0.0.0")).await;
    let port = address.parse::<std::net::SocketAddr>().unwrap().port();
    let result = probe_output(
        Command::new(test_cli::executable())
            .args(["send", "wrapped"])
            .arg(root.path().join("client"))
            .arg(server_id)
            .arg(format!("127.0.0.1:{port}")),
    )
    .await;
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"PONG\n");
}

#[tokio::test]
async fn invalid_mode_does_not_create_an_identity() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = root.path().join("unused");
    let result = probe_output(
        Command::new(test_cli::executable())
            .args(["serve", "invalid"])
            .arg(&data_dir),
    )
    .await;
    assert!(!result.status.success());
    assert!(!data_dir.exists());
}

async fn assert_two_nodes_exchange_a_message(mode: &str) {
    let root = tempfile::tempdir().unwrap();
    let server_dir = root.path().join("server");
    let client_dir = root.path().join("client");
    let (server, server_id, address) = start_server(mode, &server_dir).await;
    let result = probe_output(
        Command::new(test_cli::executable())
            .args(["send", mode])
            .arg(client_dir)
            .arg(server_id)
            .arg(&address),
    )
    .await;
    assert!(result.status.success(), "{:?}", result);
    assert_eq!(result.stdout, b"PONG\n");
    let (status, stderr) = server.finish().await;
    assert!(
        status.success(),
        "{status}: {}",
        String::from_utf8_lossy(&stderr)
    );
    if mode != "tcp" {
        std::net::UdpSocket::bind(address).expect("exited probe released its UDP listener");
    }
}

#[tokio::test]
async fn two_native_identities_exchange_a_message_over_udp() {
    assert_two_nodes_exchange_a_message("raw").await;
}

#[tokio::test]
async fn p2panda_endpoint_reaches_iroh_lookup_without_an_address_book_entry() {
    assert_two_nodes_exchange_a_message("wrapped").await;
}

#[tokio::test]
async fn two_native_identities_exchange_a_message_over_framed_tcp() {
    assert_two_nodes_exchange_a_message("tcp").await;
}

fn send_tcp_fault(addr: &str, frame: &[u8], half_close: bool) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut preface = [0; 6];
    stream.read_exact(&mut preface).unwrap();
    stream.write_all(&[127, 0, 0, 1, 0x40, 0x01]).unwrap();
    stream.write_all(frame).unwrap();
    if half_close {
        stream.shutdown(Shutdown::Write).unwrap();
    }
}

async fn assert_tcp_fault_is_bounded(frame: &[u8], half_close: bool, expected_error: &str) {
    let root = tempfile::tempdir().unwrap();
    let (mut server, server_id, address) = start_server("tcp", &root.path().join("server")).await;
    send_tcp_fault(&address, frame, half_close);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        server.child.try_wait().unwrap().is_none(),
        "malformed peer ended the server"
    );
    let result = probe_output(
        Command::new(test_cli::executable())
            .args(["send", "tcp"])
            .arg(root.path().join("client"))
            .arg(server_id)
            .arg(address),
    )
    .await;
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"PONG\n");
    let (status, stderr) = server.finish().await;
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(status.success(), "{status}: {stderr}");
    assert!(stderr.contains(expected_error), "{stderr}");
    let failed = stderr
        .lines()
        .find_map(|line| line.strip_prefix("TCP_TRAFFIC "))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|part| part.strip_prefix("failed="))
        })
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap();
    assert!(failed >= 1, "{stderr}");
}

#[tokio::test]
async fn truncated_tcp_frame_closes_without_reporting_echo_success() {
    assert_tcp_fault_is_bounded(
        &[0, 8, 1, 2, 3],
        true,
        "TCP_CLOSE result=truncated TCP frame",
    )
    .await;
}

#[tokio::test]
async fn oversized_tcp_frame_is_rejected_before_allocating_its_body() {
    assert_tcp_fault_is_bounded(&[8, 1], false, "invalid TCP frame length").await;
}

#[tokio::test]
async fn sudden_tcp_disconnect_does_not_stop_future_connections() {
    assert_tcp_fault_is_bounded(&[0], false, "TCP_CLOSE result=truncated TCP frame").await;
}

#[tokio::test]
async fn wrong_target_identity_fails_on_reachable_tcp_carrier() {
    let root = tempfile::tempdir().unwrap();
    let (_real_server, real_id, address) = start_server("tcp", &root.path().join("real")).await;
    let (_other_server, wrong_id, _) = start_server("tcp", &root.path().join("other")).await;
    assert_ne!(real_id, wrong_id);
    let result = probe_output(
        Command::new(test_cli::executable())
            .args(["send", "tcp"])
            .arg(root.path().join("client"))
            .arg(wrong_id)
            .arg(address),
    )
    .await;
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stdout.windows(4).any(|part| part == b"PONG"));
}

#[tokio::test]
async fn wrong_target_identity_fails_even_at_a_reachable_udp_address() {
    let root = tempfile::tempdir().unwrap();
    let (_real_server, real_id, address) = start_server("wrapped", &root.path().join("real")).await;
    let (_other_server, wrong_id, _) = start_server("wrapped", &root.path().join("other")).await;
    assert_ne!(real_id, wrong_id);
    let result = probe_output(
        Command::new(test_cli::executable())
            .args(["send", "wrapped"])
            .arg(root.path().join("client"))
            .arg(wrong_id)
            .arg(address),
    )
    .await;
    assert!(!result.status.success(), "{:?}", result);
    assert!(!result.stdout.windows(4).any(|part| part == b"PONG"));
}

#[tokio::test]
async fn restarting_a_node_keeps_its_identity() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = root.path().join("node");
    let (first, first_id, _) = start_server("wrapped", &data_dir).await;
    first.stop().await;
    let (_second, second_id, _) = start_server("wrapped", &data_dir).await;
    assert_eq!(first_id, second_id);
}

#[path = "../support/cli.rs"]
mod test_cli;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn probe_stdout_continues_draining_after_readiness() {
        let (reader, mut writer) = tokio::io::duplex(16);
        let (ready, readiness) = oneshot::channel::<std::io::Result<String>>();
        tokio::time::timeout(Duration::from_secs(1), async {
            let feed = async {
                writer.write_all(b"READY node address\n").await.unwrap();
                assert_eq!(readiness.await.unwrap().unwrap(), "READY node address\n");
                writer.write_all(&[b'x'; 64]).await.unwrap();
                writer.shutdown().await.unwrap();
            };
            tokio::join!(drain_probe_stdout(reader, ready), feed);
        })
        .await
        .unwrap();
    }
}

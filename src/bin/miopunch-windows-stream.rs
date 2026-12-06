//! Separate host for the opt-in Windows desktop streaming experiment.

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("MioCube desktop streaming experiment requires Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod windows {
    use std::{
        io::{self, Write},
        net::Ipv4Addr,
        path::Path,
    };

    use iroh::EndpointAddr;
    use miopunch_native_probe::{
        client_host::HostLease,
        desktop_stream_experiment::{Codec, WindowsMedia, recover_display_modes},
        native_client::{ClientError, NativeClient},
    };
    use p2panda_core::VerifyingKey;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    const USAGE: &str = concat!(
        "miopunch-windows-stream serve NODE_DIR RUNTIME_DIR VIEWER_ADDRESS.json [EVIDENCE_DIR]\n",
        "miopunch-windows-stream watch NODE_DIR RUNTIME_DIR SENDER_ADDRESS.json h264|hevc|av1 [EVIDENCE_DIR]",
    );

    fn emit(value: Value) -> io::Result<()> {
        let mut out = io::stdout().lock();
        writeln!(out, "{value}")?;
        out.flush()
    }

    pub fn run() -> Result<(), ClientError> {
        // The native node uses the same stack allowance as miopunch-client.
        const STACK: usize = 8 * 1024 * 1024;
        std::thread::Builder::new()
            .name("miocube-stream".into())
            .stack_size(STACK)
            .spawn(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .thread_stack_size(STACK)
                    .enable_all()
                    .build()?
                    .block_on(dispatch())
            })?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    async fn dispatch() -> Result<(), ClientError> {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let [verb, node, runtime, peer_file, args @ ..] = args.as_slice() else {
            return Err(USAGE.into());
        };
        let (codec, evidence) = match (verb.to_str(), args) {
            (Some("serve"), args) if args.len() <= 1 => (None, args.first().map(Path::new)),
            (Some("watch"), [codec, args @ ..]) if args.len() <= 1 => (
                Some(match codec.to_str() {
                    Some("h264") => Codec::H264,
                    Some("hevc") => Codec::Hevc,
                    Some("av1") => Codec::Av1,
                    _ => return Err(USAGE.into()),
                }),
                args.first().map(Path::new),
            ),
            _ => return Err(USAGE.into()),
        };
        let peer: EndpointAddr = serde_json::from_slice(&std::fs::read(Path::new(peer_file))?)?;
        let media = WindowsMedia::load(Path::new(runtime))?;
        let lease = HostLease::acquire(Path::new(node))?;
        if codec.is_none()
            && let Err(error) = recover_display_modes(Path::new(node))
        {
            eprintln!("MioCube could not restore the host display mode: {error}");
        }
        let client = NativeClient::open(lease.directory(), Ipv4Addr::UNSPECIFIED).await?;
        let result = if let Some(codec) = codec {
            media.watch(&client, peer, codec, evidence).await
        } else {
            serve(&client, &media, peer.id.as_bytes(), evidence, Path::new(node)).await
        };
        result.and(client.close().await)?;
        if codec.is_none() {
            emit(json!({"event": "stopped"}))?;
        }
        Ok(())
    }

    async fn serve(
        client: &NativeClient,
        media: &WindowsMedia,
        viewer: &[u8; 32],
        evidence: Option<&Path>,
        data_dir: &Path,
    ) -> Result<(), ClientError> {
        let viewer = VerifyingKey::from_bytes(viewer)?;
        let source = media.capture_host(evidence, data_dir)?;
        client
            .set_desktop_stream_member_allowed(viewer, true)
            .await?;
        client
            .set_desktop_stream_host_enabled(true, Some(source))
            .await?;
        let commands = async {
            emit(json!({"event": "ready", "address": client.address()}))?;
            let mut input = BufReader::new(tokio::io::stdin());
            loop {
                let mut line = Vec::new();
                // This is a local control pipe, never a peer command channel.
                let size = (&mut input).take(32).read_until(b'\n', &mut line).await?;
                if size == 0 || line.as_slice() == b"stop\n" || line.as_slice() == b"stop\r\n" {
                    break;
                }
                if line.as_slice() != b"revoke\n" && line.as_slice() != b"revoke\r\n" {
                    return Err::<(), ClientError>(
                        "expected revoke or stop on the local control pipe".into(),
                    );
                }
                client
                    .set_desktop_stream_member_allowed(viewer, false)
                    .await?;
                emit(json!({"event": "revoked"}))?;
            }
            Ok(())
        }
        .await;
        let disabled = client.set_desktop_stream_host_enabled(false, None).await;
        commands.and(disabled)
    }
}

#[cfg(windows)]
fn main() -> Result<(), miopunch_native_probe::native_client::ClientError> {
    windows::run()
}

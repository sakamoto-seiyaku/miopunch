mod cli;
mod file_stream;
mod output;
mod transport;
mod tty;

#[cfg(test)]
mod tests;

use std::{io, path::Path};

use clap::Parser;
use miocube_types::host_ipc::{
    LocalApiAdminAction, LocalApiEvent, LocalApiRequest, LocalApiResponse, LocalApiStreamSpec,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};

pub use cli::Cli;
use cli::{
    Acl, Admin, Backup, Command, Endpoint, FileCommand, ForwardAction, RecoveryCard, Rule, Serve,
    Switch,
};
use file_stream::{
    Credential, MAX_CREDENTIAL_BYTES, Upload, encode_base64, export_credential, passphrase,
    read_credential_text, read_secret_file,
};
use output::{CliError, Exit, Output, Result};
use transport::{StreamFrame, call, open_stream};
use tty::{Interrupt, interrupted};

/// Runs the console command and returns its process exit code.
pub fn run_cli() -> i32 {
    let (mut stdout, mut stderr) = (io::stdout(), io::stderr());
    let args: Vec<_> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => {
            let wants_json = args
                .iter()
                .skip(1)
                .take_while(|arg| arg.as_os_str() != "--")
                .any(|arg| arg.as_os_str() == "--json");
            if wants_json {
                let mut output = Output::new(true, &mut stdout, &mut stderr);
                if error.use_stderr() {
                    output.error(&CliError::usage(error.to_string()));
                } else if let Err(error) = output.success(&json!({"text": error.to_string()}), "") {
                    output.error(&error);
                    return error.exit as i32;
                }
            } else {
                let _ = error.print();
            }
            return error.exit_code();
        }
    };
    drop(args);
    let terminal = matches!(&cli.command, Command::Ssh { .. });
    let json = cli.json;
    let mut output = Output::new(json, &mut stdout, &mut stderr);
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::io(error, "start async runtime"))
        .and_then(|runtime| runtime.block_on(dispatch(cli, &mut output)));
    match result {
        Ok(exit) => exit,
        Err(error) => {
            let code = error.exit as i32;
            if terminal {
                output::report_terminal_error(json, error);
            } else {
                output.error(&error);
            }
            code
        }
    }
}

async fn dispatch(cli: Cli, out: &mut Output<'_>) -> Result<i32> {
    use LocalApiRequest as Request;

    let Cli {
        endpoint, command, ..
    } = cli;
    let request = match command {
        #[cfg(unix)]
        Command::Daemon { operator_uid } => {
            return daemon(endpoint, operator_uid, out)
                .await
                .map(|exit| exit as i32);
        }
        Command::Up => Request::Up,
        Command::Down => Request::Down,
        Command::Init { alias } => Request::Init { alias },
        Command::Join {
            credential,
            precode,
            alias,
        } => Request::Join {
            credential: credential.into(),
            precode,
            alias,
        },
        Command::Pair { cancel: true, .. } => Request::PairCancel,
        Command::Pair { alias, .. } => Request::PairStart { alias },
        Command::Set(args) => Request::SetConfig {
            alias: args.alias,
            operator: args.operator,
            clear_operator: args.clear_operator,
        },
        Command::Invite(args) if args.precode => Request::InvitePrecode {
            max_uses: args.uses.expect("--precode requires --uses"),
            ttl_secs: args.ttl.expect("--precode requires --ttl"),
        },
        Command::Invite(args) if args.guest => Request::InviteGuest {
            alias: args.alias,
            services: args.service,
            ttl_secs: args.ttl.expect("--guest requires --ttl"),
        },
        Command::Invite(_) => Request::InviteOneTime,
        Command::Requests => Request::ListRequests,
        Command::Approve { request_id } => Request::ApproveRequest { request_id },
        Command::Reject { request_id } => Request::RejectRequest { request_id },
        Command::Leave { yes } => Request::LeaveNetwork { confirm: yes },
        Command::Reapply => Request::ReapplyAfterRemoval,
        Command::Status => Request::Status,
        Command::Peers => Request::Peers,
        Command::Ping { peer, count } => Request::PeerPing { peer, count },
        Command::Netcheck => Request::Netcheck,
        Command::Links { peer, throughput } => Request::Links { peer, throughput },
        Command::Logs { max_bytes } => Request::ExportRedactedLog { max_bytes },
        Command::Ssh {
            peer,
            workspace,
            command,
        } => return tty::ssh(&endpoint, out, peer, workspace, command).await,
        Command::Serve(action) => match action {
            Serve::List => Request::ServeList,
            Serve::Add {
                target,
                label,
                allow,
            } => Request::ServeAdd {
                target,
                label,
                allowed_peers: allow,
            },
            Serve::Remove { target } => Request::ServeRemove { target },
        },
        Command::Forward(args) => {
            if let Some(action) = args.action {
                if args.peer.is_some()
                    || args.local_bind.is_some()
                    || args.remote_target.is_some()
                    || args.proto.is_some()
                    || args.bg
                {
                    return Err(CliError::usage(
                        "forward ls/rm do not accept forward creation arguments",
                    ));
                }
                match action {
                    ForwardAction::Ls => Request::ForwardList,
                    ForwardAction::Rm { id } => Request::ForwardRemove { id },
                }
            } else {
                let peer = args.peer.expect("a new forward requires a peer");
                let bind_addr = args
                    .local_bind
                    .expect("a new forward requires a local bind address");
                let target = args
                    .remote_target
                    .expect("a new forward requires a remote target");
                let protocol = args.proto.unwrap_or_default().as_str().to_owned();
                if args.bg {
                    Request::ForwardAddBg {
                        peer,
                        bind_addr,
                        target,
                        protocol,
                    }
                } else {
                    return foreground_forward(&endpoint, out, peer, bind_addr, target, protocol)
                        .await
                        .map(|exit| exit as i32);
                }
            }
        }
        Command::File(action) => match action {
            FileCommand::Ls => Request::FilesList,
            FileCommand::Approve { task_id } => Request::FileApprove { task_id },
            FileCommand::Reject { task_id } => Request::FileReject { task_id },
            FileCommand::Cancel { task_id } => Request::FileCancel { task_id },
            FileCommand::Resume { task_id } => Request::FileResume { task_id },
            FileCommand::Send { peer, paths } => {
                let mut interrupt = Interrupt::new()?;
                let send = async {
                    // Validate all paths before offering any files.
                    let uploads = paths
                        .iter()
                        .map(|path| Upload::open(path))
                        .collect::<Result<Vec<_>>>()?;
                    for upload in uploads {
                        upload.send(endpoint.connect().await?, &peer, out).await?;
                    }
                    out.success(
                        &json!({"status":"ok", "sent":paths.len()}),
                        format_args!("Sent {} file(s).", paths.len()),
                    )?;
                    Ok(Exit::Ok)
                };
                return tokio::select! {
                    result = send => result.map(|exit| exit as i32),
                    _ = interrupt.wait() => Err(interrupted()),
                };
            }
            FileCommand::Recv { task_id, directory } => {
                let mut interrupt = Interrupt::new()?;
                let recv = async {
                    // FilesList supplies the task's direction and file kind.
                    // The stream's own receipt supplies the destination name and length.
                    let response = rpc(&endpoint, Request::FilesList, out).await?;
                    let LocalApiResponse::Files { tasks } = response else {
                        return Err(CliError::failed("daemon did not return file tasks"));
                    };
                    let task = tasks
                        .iter()
                        .find(|task| task.id == task_id && task.direction == "receive")
                        .ok_or_else(|| CliError::failed(format!("no receive task {task_id}")))?;
                    let (saved, bytes) =
                        file_stream::receive(endpoint.connect().await?, task, &directory, out)
                            .await?;
                    out.success(&json!({"status":"ok", "task_id":task.id, "path":saved.to_string_lossy(), "bytes":bytes}),
                        format_args!("Saved {}", saved.display()))?;
                    Ok(Exit::Ok)
                };
                return tokio::select! {
                    result = recv => result.map(|exit| exit as i32),
                    _ = interrupt.wait() => Err(interrupted()),
                };
            }
        },
        Command::Acl(action) => match action {
            Acl::Show => Request::AclGet,
            Acl::Service { name, state } => Request::AclSetService {
                service: name,
                enabled: matches!(state, Switch::On),
            },
            Acl::Peer {
                peer,
                service,
                rule,
            } => Request::AclSetPeerRule {
                peer,
                service,
                allowed: matches!(rule, Rule::Allow),
            },
        },
        Command::Backup(action) => match action {
            Backup::Export {
                out_file,
                passphrase_file,
            } => {
                let request = Request::BackupExport {
                    passphrase: passphrase(passphrase_file.as_deref(), out).await?,
                };
                return export(&endpoint, request, &out_file, Credential::Backup, out)
                    .await
                    .map(|exit| exit as i32);
            }
            Backup::Import {
                in_file,
                passphrase_file,
            } => {
                let bytes = read_secret_file(&in_file, MAX_CREDENTIAL_BYTES)?;
                let mut encoded = encode_base64(&bytes);
                Request::BackupImport {
                    passphrase: passphrase(passphrase_file.as_deref(), out).await?,
                    bytes_b64: std::mem::take(&mut *encoded),
                }
            }
        },
        Command::RecoveryCard(action) => match action {
            RecoveryCard::Export {
                out_file,
                passphrase_file,
                paper_plaintext,
                confirm_plaintext_paper,
            } => {
                let request = if paper_plaintext {
                    Request::RecoveryCardExportPaper {
                        confirm_plaintext_paper,
                    }
                } else {
                    Request::RecoveryCardExport {
                        passphrase: passphrase(passphrase_file.as_deref(), out).await?,
                    }
                };
                return export(&endpoint, request, &out_file, Credential::RecoveryCard, out)
                    .await
                    .map(|exit| exit as i32);
            }
            RecoveryCard::Ack => Request::AcknowledgeRecoverySaved,
            RecoveryCard::Verify {
                in_file,
                passphrase_file,
            } => {
                let mut text = read_credential_text(&in_file)?;
                let passphrase = if passphrase_file.is_none()
                    && text.trim_start().starts_with("miopunch-recovery:1:")
                {
                    None
                } else {
                    Some(passphrase(passphrase_file.as_deref(), out).await?)
                };
                Request::RecoveryCardVerify {
                    card_text: std::mem::take(&mut *text),
                    passphrase,
                }
            }
        },
        Command::Admin(action) => {
            use LocalApiAdminAction as Action;

            let action = match action {
                Admin::Role { peer, role } => Action::RoleSet {
                    peer,
                    role: role.into(),
                },
                Admin::Remove { peer } => Action::StrongRemove {
                    peer,
                    confirm: true,
                },
                Admin::Custody => Action::CustodyStatus,
                Admin::Rotate { trigger: false } => Action::RotationStatus,
                Admin::Rotate { trigger: true } => Action::RotationTrigger,
                Admin::Migrate => Action::MigrationStatus,
                Admin::ReplaceExport {
                    out: path,
                    passphrase_file,
                } => {
                    let request = Request::AdminAction {
                        action: Action::ReplacementExport {
                            passphrase: passphrase(passphrase_file.as_deref(), out).await?,
                        },
                    };
                    return export(&endpoint, request, &path, Credential::Replacement, out)
                        .await
                        .map(|exit| exit as i32);
                }
                Admin::ReplaceImport {
                    r#in,
                    passphrase_file,
                } => {
                    let bytes = read_secret_file(&r#in, MAX_CREDENTIAL_BYTES)?;
                    let mut encoded = encode_base64(&bytes);
                    Action::ReplacementImport {
                        passphrase: passphrase(passphrase_file.as_deref(), out).await?,
                        bytes_b64: std::mem::take(&mut *encoded).into(),
                    }
                }
            };
            Request::AdminAction { action }
        }
    };

    let mut interrupt = Interrupt::new()?;
    let run = async { dispatch_request(&mut endpoint.connect().await?, request, out).await };
    tokio::select! {
        result = run => result.map(|exit| exit as i32),
        _ = interrupt.wait() => Err(interrupted()),
    }
}

async fn dispatch_request(
    connection: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: LocalApiRequest,
    out: &mut Output<'_>,
) -> Result<Exit> {
    let mut live_ping = false;
    let mut throughput_failed = false;
    let result = call(connection, request, |event| {
        live_ping |= matches!(event, LocalApiEvent::PingReply { .. });
        if let LocalApiEvent::ThroughputFinished { result, .. } = event {
            throughput_failed |= result.failure.is_some();
        }
        out.event(event)
    })
    .await?;
    let exit = out.response(&result, live_ping)?;
    Ok(if throughput_failed && exit == Exit::Ok {
        Exit::Failed
    } else {
        exit
    })
}

async fn rpc(
    endpoint: &Endpoint,
    request: LocalApiRequest,
    out: &mut Output<'_>,
) -> Result<LocalApiResponse> {
    call(&mut endpoint.connect().await?, request, |event| {
        out.event(event)
    })
    .await
}

async fn export(
    endpoint: &Endpoint,
    request: LocalApiRequest,
    path: &Path,
    kind: Credential,
    out: &mut Output<'_>,
) -> Result<Exit> {
    let mut interrupt = Interrupt::new()?;
    let result = tokio::select! {
        result = rpc(endpoint, request, out) => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    export_credential(path, result, kind)?;
    out.success(
        &json!({"status":"ok", "path":path.to_string_lossy()}),
        format_args!("Wrote {}", path.display()),
    )?;
    Ok(Exit::Ok)
}

async fn foreground_forward(
    endpoint: &Endpoint,
    out: &mut Output<'_>,
    peer: String,
    bind_addr: String,
    target: String,
    protocol: String,
) -> Result<Exit> {
    let mut interrupt = Interrupt::new()?;
    let message =
        format!("Forwarding {protocol} {bind_addr} to {peer} {target}. Press Ctrl+C to stop.");
    let spec = LocalApiStreamSpec::ForwardForeground {
        peer,
        bind_addr,
        target,
        protocol,
    };
    let (mut reader, mut writer, _) = tokio::select! {
        result = async { open_stream(endpoint.connect().await?, spec, |event| out.event(event)).await } => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    out.notice(&message)?;
    loop {
        tokio::select! {
            _ = interrupt.wait() => {
                let confirmed = async {
                    writer.close().await?;
                    loop {
                        match reader.next().await? {
                            StreamFrame::Closed { .. } => return Ok(()),
                            StreamFrame::Event(_) => {}
                            StreamFrame::Data(_) => return Err(CliError::failed("unexpected data on foreground forward")),
                        }
                    }
                };
                match tokio::time::timeout(std::time::Duration::from_secs(5), confirmed).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => return Err(CliError::failed(format!(
                        "forward teardown unconfirmed: {error}",
                    ))),
                    Err(_) => return Err(CliError::failed(
                        "forward teardown unconfirmed: timed out waiting for the daemon",
                    )),
                }
                break;
            },
            frame = reader.next() => match frame? {
                StreamFrame::Event(event) => out.event(&event)?,
                StreamFrame::Closed { .. } => break,
                StreamFrame::Data(_) => return Err(CliError::failed("unexpected data on foreground forward")),
            },
        }
    }
    drop(reader);
    drop(writer);
    out.success(&json!({"status":"ok"}), "Forward closed.")?;
    Ok(Exit::Ok)
}

#[cfg(unix)]
async fn daemon(
    endpoint: Endpoint,
    operator_uid: Option<u32>,
    out: &mut Output<'_>,
) -> Result<Exit> {
    use miopunch_native_probe::unix_local_api::{
        CancellationToken, UnixDaemonConfig, default_socket_path, run_unix_daemon,
    };

    if endpoint.pipe.is_some() || endpoint.service_name.is_some() {
        return Err(CliError::usage(
            "--pipe and --service-name are Windows options",
        ));
    }
    let explicit_dir = endpoint.data_dir.is_some();
    let data_dir = endpoint
        .data_dir
        .or_else(transport::user_data_dir)
        .ok_or_else(|| CliError::usage("no home directory; use --data-dir"))?;
    let data_dir = std::path::absolute(data_dir)?;
    let socket_path = endpoint
        .socket
        .or_else(|| (!explicit_dir).then(transport::runtime_socket).flatten())
        .unwrap_or_else(|| default_socket_path(&data_dir));
    let socket_path = std::path::absolute(socket_path)?;
    let mut interrupt = Interrupt::new()?;
    let shutdown = CancellationToken::new();
    let run = run_unix_daemon(
        UnixDaemonConfig {
            data_dir,
            socket_path,
            operator_uid,
        },
        shutdown.clone(),
    );
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => result,
        _ = interrupt.wait() => {
            shutdown.cancel();
            run.await
        }
    }
    .map_err(CliError::failed)?;
    out.success(&json!({"status":"stopped"}), "Daemon stopped.")?;
    Ok(Exit::Ok)
}

mod cli;
mod file_stream;
mod output;
mod transport;
mod tty;
mod windows_installer;

#[cfg(test)]
mod tests;

use std::{
    io,
    path::{Path, PathBuf},
};

use clap::Parser;
use miocube_core::virtual_network::ip_pool::Ipv4Cidr;
use miocube_native::local_api::{read_recovery_card_file, verify_recovery_card};
use miocube_types::{
    host_ipc::{
        ArchiveOperation, ConfigEdit, LocalApiAdminAction, LocalApiAdminResult, LocalApiEvent,
        LocalApiOfferSelector as Offer, LocalApiPeerSelector as Peer, LocalApiReplacementStatus,
        LocalApiRequest, LocalApiResponse, LocalApiStreamSpec, StreamOpenMeta,
    },
    virtual_network::{
        SubnetAcceptMode, SubnetConflictQuery, VirtualNetworkProto, VirtualNetworkRuleEffect,
        VirtualNetworkSelectorDto,
    },
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};

pub use cli::Cli;
use cli::{
    Acl, Admin, Backup, Command, Endpoint, FileCommand, ForwardAction, OfferSelection,
    RecoveryCard, Route, RouteMode, Rule, Serve, SetArgs, Switch, VirtualAclTarget,
};
use file_stream::{CredentialOutput, Selection, UploadTarget, passphrase, read_secret_file};
use output::{CliError, Exit, Output, Result, UploadReport, UploadResult};
use transport::{Session, StreamFrame, call, open_stream};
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
    let mut builder = match &cli.command {
        #[cfg(unix)]
        Command::Daemon { .. } => tokio::runtime::Builder::new_multi_thread(),
        Command::Forward(args) if args.action.is_none() && !args.bg => {
            tokio::runtime::Builder::new_multi_thread()
        }
        Command::Ssh { .. }
        | Command::File(
            FileCommand::Send { .. }
            | FileCommand::Recv { .. }
            | FileCommand::Resume {
                source: Some(_), ..
            },
        ) => tokio::runtime::Builder::new_multi_thread(),
        _ => tokio::runtime::Builder::new_current_thread(),
    };
    let result = builder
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
    let mut session = Session::new(&endpoint);
    let request = match command {
        Command::InternalInstaller(action) => {
            return Ok(windows_installer::run(action, endpoint.data_dir));
        }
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
        Command::Pair { current: true, .. } => Request::PairCurrent,
        Command::Pair { alias, .. } => Request::PairStart { alias },
        Command::Set(args) => set_request(args, out)?,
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
        Command::Approve(args) => Request::ApproveRequest {
            applicant: args.applicant.to_string(),
            request_id: args.request_id,
        },
        Command::Reject(args) => Request::RejectRequest {
            applicant: args.applicant.to_string(),
            request_id: args.request_id,
        },
        Command::Leave { yes } => Request::LeaveNetwork { confirm: yes },
        Command::Reapply => Request::ReapplyAfterRemoval,
        Command::Status => Request::Status,
        Command::Peers => Request::Peers,
        Command::Ping { peer, count } => Request::PeerPing { peer, count },
        Command::Netcheck => Request::Netcheck,
        Command::Links(args) => match args.action {
            Some(cli::LinksAction::Reprobe { peer }) => Request::ReprobeMemberDirect { peer },
            None if args.reprobe => Request::ReprobeMemberDirect {
                peer: args.peer.expect("reprobe requires a peer"),
            },
            None => Request::Links {
                peer: args.peer,
                throughput: args.throughput,
            },
        },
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
            FileCommand::Abandon { task_id } => Request::FileAbandon { task_id },
            FileCommand::Resume {
                task_id,
                source: None,
            } => Request::FileResume { task_id },
            FileCommand::Resume {
                task_id,
                source: Some(path),
            } => {
                let mut interrupt = Interrupt::new()?;
                return send_files(
                    session,
                    UploadTarget::Task(&task_id),
                    &[path],
                    out,
                    interrupt.wait(),
                )
                .await;
            }
            FileCommand::Send { peer, paths } => {
                let mut interrupt = Interrupt::new()?;
                return send_files(
                    session,
                    UploadTarget::Peer(&peer),
                    &paths,
                    out,
                    interrupt.wait(),
                )
                .await;
            }
            FileCommand::Recv { task_id, directory } => {
                let mut interrupt = Interrupt::new()?;
                let recv = async {
                    // FilesList supplies the task's direction and file kind.
                    // The stream's own receipt supplies the destination name and length.
                    let response = rpc(&mut session, Request::FilesList, out).await?;
                    let LocalApiResponse::Files { tasks } = response else {
                        return Err(CliError::failed("daemon did not return file tasks"));
                    };
                    let task = tasks
                        .iter()
                        .find(|task| task.id == task_id && task.direction == "receive")
                        .ok_or_else(|| CliError::failed(format!("no receive task {task_id}")))?;
                    let (saved, bytes) =
                        file_stream::receive(session.stream().await?, task, &directory, out)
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
            Acl::Vnet { provider } => match provider.as_deref().map(peer_selector) {
                Some(provider @ Peer::Alias(_)) => Request::VirtualNetworkAclBy { provider },
                Some(Peer::Key(key)) => Request::VirtualNetworkAcl {
                    provider: Some(key),
                },
                None => Request::VirtualNetworkAcl { provider: None },
            },
            Acl::VnetSet { target, rule } => acl_rule_request(target, &rule, false)?,
            Acl::SubnetSet { target, rule } => acl_rule_request(target, &rule, true)?,
        },
        Command::Route(action) => match action {
            Route::Status => Request::VirtualNetworkStatus,
            Route::Ls => Request::SubnetRoutes,
            Route::Conflicts {
                route_id,
                revision,
                reason,
                via6,
                offset,
            } => Request::SubnetConflicts {
                query: SubnetConflictQuery {
                    revision,
                    route_id,
                    reason,
                    mode: if via6 {
                        SubnetAcceptMode::Via6
                    } else {
                        SubnetAcceptMode::BareIpv4
                    },
                    offset,
                },
            },
            Route::Advertise {
                cidr,
                site_route_id,
                label,
                backup_for,
            } => Request::AdvertiseSubnetRoute {
                prefix: cidr.to_string(),
                route_id: site_route_id,
                backup_for_route_id: backup_for,
                label,
            },
            Route::Withdraw(selection) => match offer_selection(selection)? {
                (Offer::Exact(offer_id), None) => Request::WithdrawSubnetRoute { offer_id },
                (offer, provider) => Request::WithdrawSubnetRouteBy { offer, provider },
            },
            Route::Approve {
                selection,
                route_id,
                priority,
            } => match offer_selection(selection)? {
                (Offer::Exact(offer_id), None) => Request::ApproveSubnetRoute {
                    offer_id,
                    approve_as_backup_for: route_id,
                    priority,
                },
                (offer, provider) => Request::ApproveSubnetRouteBy {
                    offer,
                    provider,
                    approve_as_backup_for: route_id,
                    priority,
                },
            },
            Route::Revoke { offer_id } => Request::RevokeSubnetRoute { offer_id },
            Route::Accept {
                route_id,
                state,
                off,
                via6,
                mode,
                provider,
            } => {
                if provider.is_some() {
                    return Err(CliError::usage(
                        "LocalAPI cannot select a preferred provider; omit --provider",
                    ));
                }
                let enabled = !off && !matches!(state, Some(Switch::Off));
                if !enabled && (via6 || mode.is_some()) {
                    return Err(CliError::usage(
                        "cannot select a route mode when turning acceptance off",
                    ));
                }
                Request::AcceptSubnetRoute {
                    route_id,
                    enabled,
                    via6: via6 || matches!(mode, Some(RouteMode::Via6)),
                }
            }
            Route::Unaccept { route_id } => Request::AcceptSubnetRoute {
                route_id,
                enabled: false,
                via6: false,
            },
        },
        Command::Backup(action) => match action {
            Backup::Export {
                out_file,
                passphrase_file,
            } => {
                return export_archive(
                    &endpoint,
                    ArchiveOperation::BackupExport,
                    &out_file,
                    passphrase_file.as_deref(),
                    out,
                )
                .await;
            }
            Backup::Import {
                in_file,
                passphrase_file,
            } => {
                return import_archive(&endpoint, &in_file, passphrase_file.as_deref(), out).await;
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
                return export_card(&endpoint, request, &out_file, out)
                    .await
                    .map(|exit| exit as i32);
            }
            RecoveryCard::Ack => Request::AcknowledgeRecoverySaved,
            RecoveryCard::Verify {
                in_file,
                passphrase_file,
            } => {
                let text = read_recovery_card_file(in_file).await?;
                let passphrase = if passphrase_file.is_none()
                    && text.trim_start().starts_with("miocube-recovery:1:")
                {
                    None
                } else {
                    Some(passphrase(passphrase_file.as_deref(), out).await?)
                };
                let network_id = verify_recovery_card(text, passphrase).await?;
                out.verified_recovery_card(network_id)?;
                return Ok(Exit::Ok as i32);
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
                Admin::Rotate {
                    confirm: Some(id), ..
                } => Action::RotationConfirm { id },
                Admin::Rotate { trigger: true, .. } => Action::RotationTrigger,
                Admin::Rotate { .. } => Action::RotationStatus,
                Admin::Migrate => Action::MigrationStatus,
                Admin::ReplaceStatus => {
                    return replacement(&mut session, Action::ReplacementStatus, None, out).await;
                }
                Admin::ReplaceReceipt { out: path } => {
                    return replacement(&mut session, Action::ReplacementStatus, Some(&path), out)
                        .await;
                }
                Admin::ReplaceFinalize { receipt } => {
                    let bytes = read_secret_file(
                        &receipt,
                        miocube_types::host_ipc::frame::MAX_FRAME_BYTES,
                    )?;
                    let text = std::str::from_utf8(&bytes)
                        .map_err(|_| CliError::usage("replacement receipt must be UTF-8"))?;
                    let action = Action::FinalizeReplacement {
                        receipt: text.to_owned().into(),
                    };
                    return replacement(&mut session, action, None, out).await;
                }
                Admin::ReplaceAbort {
                    package_id,
                    target_not_activated,
                } => {
                    let action = Action::AbortReplacement {
                        package_id,
                        target_not_activated,
                    };
                    return replacement(&mut session, action, None, out).await;
                }
                Admin::ReplaceExport {
                    out: path,
                    passphrase_file,
                } => {
                    return export_archive(
                        &endpoint,
                        ArchiveOperation::ReplacementExport,
                        &path,
                        passphrase_file.as_deref(),
                        out,
                    )
                    .await;
                }
                Admin::ReplaceImport {
                    r#in,
                    passphrase_file,
                } => {
                    return import_archive(&endpoint, &r#in, passphrase_file.as_deref(), out).await;
                }
            };
            Request::AdminAction { action }
        }
        Command::NetworkPolicy(cmd) => match cmd {
            cli::NetworkPolicyCmd::Show => Request::NetworkPolicyGet,
            cli::NetworkPolicyCmd::Reset => Request::NetworkPolicyResetOfficial,
            cli::NetworkPolicyCmd::ProbeNode {
                url,
                token,
                token_file,
                token_stdin,
            } => {
                let resolved_token = if let Some(path) = token_file {
                    let raw = std::fs::read_to_string(&path)?;
                    let trimmed = raw.trim().to_owned();
                    (!trimmed.is_empty()).then_some(trimmed)
                } else if token_stdin {
                    let mut raw = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw)?;
                    let trimmed = raw.trim().to_owned();
                    (!trimmed.is_empty()).then_some(trimmed)
                } else {
                    token
                };
                Request::ProbeCustomNode {
                    url,
                    token: resolved_token.map(Into::into),
                }
            }
            cli::NetworkPolicyCmd::Set { file } => {
                let bytes = if file == Path::new("-") {
                    let mut buf = Vec::new();
                    std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)?;
                    buf
                } else {
                    std::fs::read(&file)?
                };
                let policy: miocube_types::network_policy::NetworkAccessPolicy =
                    serde_json::from_slice(&bytes).map_err(|err| {
                        CliError::usage(format!("invalid network policy JSON: {err}"))
                    })?;
                Request::NetworkPolicySet { policy }
            }
        },
        Command::NetworkPrefs(cmd) => match cmd {
            cli::NetworkPrefsCmd::Show => Request::NetworkPrefsGet,
            cli::NetworkPrefsCmd::Set {
                listen_port,
                pause_member_relay_on_metered,
                egress_mode,
            } => {
                if listen_port.is_none()
                    && pause_member_relay_on_metered.is_none()
                    && egress_mode.is_none()
                {
                    return Err(CliError::usage(
                        "specify --listen-port, --pause-member-relay-on-metered, and/or --egress-mode",
                    ));
                }
                let LocalApiResponse::NetworkPrefs { mut prefs } =
                    rpc(&mut session, Request::NetworkPrefsGet, out).await?
                else {
                    return Err(CliError::failed("expected local network preferences"));
                };
                if let Some(port) = listen_port {
                    prefs.listen_port = (port != 0).then_some(port);
                }
                if let Some(sw) = pause_member_relay_on_metered {
                    prefs.pause_member_relay_on_metered = matches!(sw, Switch::On);
                }
                if let Some(mode) = egress_mode {
                    prefs.egress_mode = mode.into();
                }
                Request::NetworkPrefsSet { prefs }
            }
        },
        Command::DailySubprefs(cmd) => match cmd {
            cli::DailySubprefsCmd::Show => Request::DailySubprefsGet,
            cli::DailySubprefsCmd::Set {
                clipboard_images,
                notification_sound,
                sync_lock_screen,
            } => {
                if clipboard_images.is_none()
                    && notification_sound.is_none()
                    && sync_lock_screen.is_none()
                {
                    return Err(CliError::usage(
                        "specify at least one daily sub-preference flag",
                    ));
                }
                Request::DailySubprefsSet {
                    clipboard_allow_images: clipboard_images.map(|s| matches!(s, Switch::On)),
                    notification_sound_enabled: notification_sound.map(|s| matches!(s, Switch::On)),
                    desktop_input_sync_lock_screen: sync_lock_screen
                        .map(|s| matches!(s, Switch::On)),
                }
            }
        },
    };

    let mut interrupt = Interrupt::new()?;
    let run = session.control(async |connection| dispatch_request(connection, request, out).await);
    tokio::select! {
        result = run => result.map(|exit| exit as i32),
        _ = interrupt.wait() => Err(interrupted()),
    }
}

async fn send_files(
    mut session: Session<'_>,
    target: UploadTarget<'_>,
    paths: &[PathBuf],
    out: &mut Output<'_>,
    interrupt: impl Future<Output = ()>,
) -> Result<i32> {
    let mut reports: Vec<_> = paths
        .iter()
        .map(|path| UploadReport {
            path: path.to_string_lossy(),
            task_id: None,
            result: UploadResult::NotAttempted,
        })
        .collect();
    // Preflight every handle before discovery, then pin one verified source per send.
    let mut uploads = Vec::with_capacity(paths.len());
    let mut pins = 0;
    for (path, report) in paths.iter().zip(&mut reports) {
        match Selection::check(path, target, &mut pins) {
            Ok(upload) => uploads.push(upload),
            Err(error) => {
                let exit = report.fail(error);
                return out.uploads(&reports, exit);
            }
        }
    }

    let mut owner = None;
    // FileSend checks current membership on every open. Only a non-ID
    // selector needs discovery to pin the recipient across the selection.
    let mut destination = match target {
        UploadTarget::Task(id) => Some(file_stream::Destination::Task(id)),
        UploadTarget::Peer(selector) => selector
            .trim()
            .to_ascii_lowercase()
            .parse()
            .ok()
            .map(file_stream::Destination::Peer),
    };
    tokio::pin!(interrupt);
    let mut exit = Exit::Ok;
    for (upload, report) in uploads.into_iter().zip(&mut reports) {
        let result = tokio::select! {
            biased;
            _ = &mut interrupt => {
                exit = Exit::Failed;
                break;
            }
            result = async {
                let upload = upload.reopen(target)?;
                if paths.len() > 1 {
                    let LocalApiResponse::Status { snapshot } =
                        rpc(&mut session, LocalApiRequest::Status, out).await?
                    else {
                        return Err(CliError::failed("expected daemon status"));
                    };
                    let identity = snapshot.node_id.zip(snapshot.network_id)
                        .ok_or_else(|| CliError::failed("missing daemon identity"))?;
                    if *owner.get_or_insert(identity) != identity {
                        return Err(CliError::failed("node or network changed during file selection"));
                    }
                }
                let resolved = match destination {
                    Some(destination) => destination,
                    None => {
                        let UploadTarget::Peer(selector) = target else {
                            unreachable!("resume already has a task ID");
                        };
                        let LocalApiResponse::Peers { peers } =
                            rpc(&mut session, LocalApiRequest::Peers, out).await?
                        else {
                            return Err(CliError::failed("expected daemon peers"));
                        };
                        let resolved = file_stream::Destination::Peer(
                            miocube_native::peer_selection::resolve_peer(&peers, selector)?
                        );
                        destination = Some(resolved);
                        resolved
                    }
                };
                upload.send(resolved, session.stream().await?, out, report).await
            } => result,
        };
        if let Err(error) = result {
            exit = report.fail(error);
            break;
        }
        if !report.completed() {
            exit = Exit::Failed;
            break;
        }
    }
    out.uploads(&reports, exit)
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
    endpoint: &mut Session<'_>,
    request: LocalApiRequest,
    out: &mut Output<'_>,
) -> Result<LocalApiResponse> {
    endpoint
        .control(async |connection| call(connection, request, |event| out.event(event)).await)
        .await
}

fn set_request(args: SetArgs, out: &mut Output<'_>) -> Result<LocalApiRequest> {
    if let Some(state) = args.vnet {
        return Ok(LocalApiRequest::SetVirtualNetworkEnabled {
            enabled: matches!(state, Switch::On),
        });
    }
    if let Some(pool) = args.vnet_pool {
        out.notice("Changing the pools may briefly disconnect existing virtual IP connections.")?;
        return Ok(LocalApiRequest::SetVirtualNetworkPool {
            ipv4_cidr: pool.to_string(),
            ula_prefix: args.vnet_ula.filter(|ula| !ula.is_empty()),
        });
    }
    if args.claim_vip.is_some() || args.claim_vip6.is_some() {
        return Err(CliError::usage(
            "claim by salt using --vnet-claim-ipv4-salt or --vnet-claim-ipv6-salt",
        ));
    }
    if args.vnet_claim_ipv4_salt.is_some() || args.vnet_claim_ipv6_salt.is_some() {
        return Ok(LocalApiRequest::ClaimVirtualIp {
            ipv4_salt: args.vnet_claim_ipv4_salt,
            ipv6_salt: args.vnet_claim_ipv6_salt,
        });
    }
    if args.port_mapping.is_some()
        || args.port_mapping_upnp.is_some()
        || args.port_mapping_pcp.is_some()
        || args.port_mapping_nat_pmp.is_some()
    {
        let base = args.port_mapping.map(|s| matches!(s, Switch::On));
        return Ok(LocalApiRequest::SetConfig(ConfigEdit::SetPortMapping {
            upnp: args
                .port_mapping_upnp
                .map(|s| matches!(s, Switch::On))
                .or(base),
            pcp: args
                .port_mapping_pcp
                .map(|s| matches!(s, Switch::On))
                .or(base),
            nat_pmp: args
                .port_mapping_nat_pmp
                .map(|s| matches!(s, Switch::On))
                .or(base),
        }));
    }
    let edit = match (args.alias, args.operator, args.clear_operator) {
        (Some(alias), None, false) => ConfigEdit::SetAlias { alias },
        (None, Some(operator), false) => ConfigEdit::SetOperator { operator },
        (None, None, true) => ConfigEdit::ClearOperator {},
        _ => return Err(CliError::usage("specify exactly one setting to change")),
    };
    Ok(LocalApiRequest::SetConfig(edit))
}

fn peer_selector(name: &str) -> Peer {
    match name.parse() {
        Ok(key) => Peer::Key(key),
        Err(_) => Peer::Alias(name.to_owned()),
    }
}

fn offer_selection(selection: OfferSelection) -> Result<(Offer, Option<Peer>)> {
    let offer = match selection.offer.strip_prefix("offer:") {
        Some(hex) => Offer::Exact(
            hex.parse()
                .map_err(|_| CliError::usage("expected offer:<64 hex digits>"))?,
        ),
        None => Offer::Bare(selection.offer),
    };
    Ok((offer, selection.provider.as_deref().map(peer_selector)))
}

struct VirtualAclRule<'a> {
    peer: &'a str,
    subnet: Option<(&'a str, Option<Ipv4Cidr>)>,
    selector: VirtualNetworkSelectorDto,
    effect: VirtualNetworkRuleEffect,
}

fn parse_virtual_acl_rule(spec: &str, subnet: bool) -> Result<VirtualAclRule<'_>> {
    let mut fields = spec.split(':');
    let effect = match fields.next() {
        Some("allow") => VirtualNetworkRuleEffect::Allow,
        Some("deny") => VirtualNetworkRuleEffect::Deny,
        _ => return Err(CliError::usage("--rule must start with allow: or deny:")),
    };
    let peer = fields
        .next()
        .filter(|peer| !peer.trim().is_empty())
        .ok_or_else(|| CliError::usage("--rule requires a peer alias or signing-key ID"))?;
    if peer == "all" {
        return Err(CliError::usage(
            "LocalAPI does not support all-peers ACL rules; specify one peer",
        ));
    }
    let subnet = if subnet {
        let route_id = fields
            .next()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| CliError::usage("--rule requires a route ID"))?;
        let prefix = match fields.next() {
            Some("any") => None,
            Some(prefix) => Some(
                prefix
                    .parse()
                    .map_err(|_| CliError::usage("--rule subnet must be an IPv4 CIDR or any"))?,
            ),
            None => return Err(CliError::usage("--rule requires a subnet CIDR or any")),
        };
        Some((route_id, prefix))
    } else {
        None
    };
    let proto = match fields.next() {
        Some("any") => None,
        Some("tcp") => Some(VirtualNetworkProto::Tcp),
        Some("udp") => Some(VirtualNetworkProto::Udp),
        Some("icmp") => Some(VirtualNetworkProto::Icmp),
        _ => {
            return Err(CliError::usage(
                "--rule protocol must be any, tcp, udp, or icmp",
            ));
        }
    };
    let (port_start, port_end) = match fields.next() {
        None => (None, None),
        Some(ports) => {
            if !matches!(
                proto,
                Some(VirtualNetworkProto::Tcp | VirtualNetworkProto::Udp)
            ) {
                return Err(CliError::usage("--rule ports require tcp or udp"));
            }
            let (start, end) = ports.split_once('-').unwrap_or((ports, ports));
            let invalid =
                || CliError::usage("--rule ports must satisfy 1 <= start <= end <= 65535");
            let start: u16 = start.parse().map_err(|_| invalid())?;
            let end: u16 = end.parse().map_err(|_| invalid())?;
            if start == 0 || start > end {
                return Err(invalid());
            }
            (Some(start), Some(end))
        }
    };
    if fields.next().is_some() {
        return Err(CliError::usage("--rule has too many fields"));
    }
    Ok(VirtualAclRule {
        peer,
        subnet,
        selector: VirtualNetworkSelectorDto {
            proto,
            port_start,
            port_end,
        },
        effect,
    })
}

fn acl_rule_request(target: VirtualAclTarget, spec: &str, subnet: bool) -> Result<LocalApiRequest> {
    let rule = parse_virtual_acl_rule(spec, subnet)?;
    let provider = target.provider.as_deref().map(peer_selector);
    let peer = peer_selector(rule.peer);
    let effect = (!target.clear).then_some(rule.effect);
    let selector = rule.selector;
    if let Peer::Key(peer) = &peer
        && !matches!(provider, Some(Peer::Alias(_)))
    {
        let provider = match provider {
            Some(Peer::Key(id)) => Some(id),
            _ => None,
        };
        return Ok(match rule.subnet {
            None => LocalApiRequest::SetVirtualIpRule {
                provider,
                peer: *peer,
                selector,
                effect,
            },
            Some((route_id, prefix)) => LocalApiRequest::SetSubnetRule {
                provider,
                route_id: route_id.into(),
                peer: *peer,
                sub_prefix: prefix.map(|prefix| prefix.to_string()),
                selector,
                effect,
            },
        });
    }
    Ok(match rule.subnet {
        None => LocalApiRequest::SetVirtualIpRuleBy {
            provider,
            peer,
            selector,
            effect,
        },
        Some((route_id, prefix)) => LocalApiRequest::SetSubnetRuleBy {
            provider,
            route_id: route_id.into(),
            peer,
            sub_prefix: prefix.map(|prefix| prefix.to_string()),
            selector,
            effect,
        },
    })
}

async fn replacement(
    session: &mut Session<'_>,
    action: LocalApiAdminAction,
    receipt_path: Option<&Path>,
    out: &mut Output<'_>,
) -> Result<i32> {
    use LocalApiAdminAction as Action;
    use LocalApiReplacementStatus as Status;

    let finalize = matches!(action, Action::FinalizeReplacement { .. });
    let abort = matches!(action, Action::AbortReplacement { .. });
    let request = LocalApiRequest::AdminAction { action };
    let mut interrupt = Interrupt::new()?;
    let result = tokio::select! {
        result = rpc(session, request, out) => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    let LocalApiResponse::AdminAction {
        result: LocalApiAdminResult::ReplacementStatus { replacement },
    } = &result
    else {
        return Err(CliError::failed("replacement operation not confirmed"));
    };
    if let Some(path) = receipt_path {
        let Status::TargetReady { receipt, .. } = replacement else {
            return Err(CliError::failed(
                "no verified receipt available; check admin replace-status on the target",
            ));
        };
        CredentialOutput::stage(path)?.publish(receipt.as_bytes())?;
        return report_saved(path, out).map(|exit| exit as i32);
    }
    if (finalize && !matches!(replacement, Status::SourceRetired { .. }))
        || (abort && !matches!(replacement, Status::None))
    {
        return Err(CliError::failed("replacement operation not confirmed"));
    }
    out.response(&result, false).map(|exit| exit as i32)
}

async fn import_archive(
    endpoint: &Endpoint,
    path: &Path,
    password: Option<&Path>,
    out: &mut Output<'_>,
) -> Result<i32> {
    let bytes = read_secret_file(path, miocube_core::node_backup::MAX_NODE_BACKUP_FILE_LEN)?;
    let passphrase = passphrase(password, out).await?;
    let mut interrupt = Interrupt::new()?;
    let receipt = tokio::select! {
        result = async {
            transport::upload_archive(&mut endpoint.connect().await?, &bytes, passphrase).await
        } => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    out.response(&receipt, false).map(|exit| exit as i32)
}

async fn export_archive(
    endpoint: &Endpoint,
    operation: ArchiveOperation,
    path: &Path,
    password: Option<&Path>,
    out: &mut Output<'_>,
) -> Result<i32> {
    // A replacement export can pause the source even if the caller disconnects.
    let pending = CredentialOutput::stage(path)?;
    let passphrase = passphrase(password, out).await?;
    let mut interrupt = Interrupt::new()?;
    let transfer = async {
        let mut connection = endpoint.connect().await?;
        let envelope =
            transport::download_archive(&mut connection, operation, passphrase.clone()).await?;
        drop(connection);
        tokio::task::spawn_blocking(move || {
            miocube_core::node_backup::NodeBackup::import_encrypted(&envelope, &passphrase)
                .map_err(|_| CliError::failed("invalid encrypted node archive"))?;
            Ok::<_, CliError>(envelope)
        })
        .await
        .map_err(|_| CliError::failed("node archive verification stopped"))?
    };
    let envelope = tokio::select! {
        result = transfer => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    pending.publish(envelope.as_bytes())?;
    report_saved(path, out).map(|exit| exit as i32)
}

async fn export_card(
    endpoint: &Endpoint,
    request: LocalApiRequest,
    path: &Path,
    out: &mut Output<'_>,
) -> Result<Exit> {
    let mut interrupt = Interrupt::new()?;
    let mut connection = tokio::select! {
        result = endpoint.connect() => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    export_card_on(&mut connection, request, path, out, &mut interrupt).await
}

async fn export_card_on(
    connection: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: LocalApiRequest,
    path: &Path,
    out: &mut Output<'_>,
    interrupt: &mut Interrupt,
) -> Result<Exit> {
    let result = tokio::select! {
        result = call(connection, request, |event| out.event(event)) => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    let LocalApiResponse::RecoveryCard { card_text, origin } = result else {
        return Err(CliError::failed("expected a recovery card"));
    };
    CredentialOutput::stage(path)?.publish(card_text.as_bytes())?;
    drop(card_text);
    {
        let receipt = LocalApiRequest::RecordRecoveryCardDelivery { origin };
        let result = tokio::select! {
            result = call(connection, receipt, |event| out.event(event)) => result,
            _ = interrupt.wait() => Err(interrupted()),
        };
        if let Err(error) = result.and_then(|response| match response {
            LocalApiResponse::Ok => Ok(()),
            _ => Err(CliError::failed("unexpected delivery response")),
        }) {
            // A lost reply can also mean the daemon committed the receipt.
            out.success(
                &json!({"status":"saved", "path":path.to_string_lossy(), "delivery":"unconfirmed"}),
                format_args!("Wrote {}", path.display()),
            )?;
            return Err(CliError::new(
                error.exit,
                format!(
                    "recovery card delivery not confirmed: {error}. Retry export to a new path."
                ),
            ));
        }
    }
    report_saved(path, out)
}

fn report_saved(path: &Path, out: &mut Output<'_>) -> Result<Exit> {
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
    let spec = LocalApiStreamSpec::ForwardForeground {
        peer,
        bind_addr,
        target,
        protocol,
    };
    let (mut reader, mut writer, meta) = tokio::select! {
        result = async {
            open_stream(endpoint.connect().await?, spec, |event| match event {
                LocalApiEvent::StreamOpened { .. } => Ok(()),
                _ => out.event(event),
            }).await
        } => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    let StreamOpenMeta::Forward { entry } = meta else {
        return Err(CliError::failed(
            "daemon did not confirm a forward listener",
        ));
    };
    out.forward_notice(&entry)?;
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
    use miocube_native::unix_local_api::{
        CancellationToken, UnixDaemonConfig, default_socket_path, run_unix_daemon, runtime_socket,
        user_data_dir,
    };

    if endpoint.pipe.is_some() || endpoint.service_name.is_some() {
        return Err(CliError::usage(
            "--pipe and --service-name are Windows options",
        ));
    }
    let explicit_dir = endpoint.data_dir.is_some();
    let data_dir = endpoint
        .data_dir
        .or_else(user_data_dir)
        .ok_or_else(|| CliError::usage("no home directory; use --data-dir"))?;
    let data_dir = std::path::absolute(data_dir)?;
    let socket_path = endpoint
        .socket
        .or_else(|| (!explicit_dir).then(runtime_socket).flatten())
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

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
    DigestId, VerifyingKeyId,
    host_ipc::{
        ArchiveOperation, ConfigEdit, LocalApiAdminAction, LocalApiErrorCode, LocalApiEvent,
        LocalApiRequest, LocalApiResponse, LocalApiStreamSpec, StreamOpenMeta,
    },
    virtual_network::{
        PeerVirtualIpDto, SubnetOfferApproval, VirtualNetworkProto, VirtualNetworkRuleEffect,
        VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
    },
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};

pub use cli::Cli;
use cli::{
    Acl, Admin, Backup, Command, Endpoint, FileCommand, ForwardAction, OfferSelection,
    RecoveryCard, Route, RouteMode, Rule, Serve, SetArgs, Switch, VirtualAclTarget,
};
use file_stream::{CredentialOutput, Upload, UploadTarget, passphrase, read_secret_file};
use output::{CliError, Exit, Output, Result, UploadReport, UploadResult};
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
                    &endpoint,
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
                    &endpoint,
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
            Acl::Vnet { provider } => {
                let peers = vnet_peer_snapshot(&endpoint, out, provider.as_deref()).await?;
                Request::VirtualNetworkAcl {
                    provider: provider
                        .as_deref()
                        .map(|name| vnet_peer(name, &peers))
                        .transpose()?,
                }
            }
            Acl::VnetSet { target, rule } => {
                acl_rule_request(target, &rule, false, &endpoint, out).await?
            }
            Acl::SubnetSet { target, rule } => {
                acl_rule_request(target, &rule, true, &endpoint, out).await?
            }
        },
        Command::Route(action) => match action {
            Route::Status => Request::VirtualNetworkStatus,
            Route::Ls => {
                let status = virtual_network_status(&endpoint, out).await?;
                return out.subnet_routes(&status.routes).map(|()| Exit::Ok as i32);
            }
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
            Route::Withdraw(selection) => Request::WithdrawSubnetRoute {
                offer_id: route_offer_id(selection, &endpoint, out).await?,
            },
            Route::Approve {
                selection,
                route_id,
                priority,
            } => Request::ApproveSubnetRoute {
                offer_id: route_offer_id(selection, &endpoint, out).await?,
                approve_as_backup_for: route_id,
                priority,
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
                Admin::Rotate { trigger: false } => Action::RotationStatus,
                Admin::Rotate { trigger: true } => Action::RotationTrigger,
                Admin::Migrate => Action::MigrationStatus,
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
    };

    let mut interrupt = Interrupt::new()?;
    let run = async { dispatch_request(&mut endpoint.connect().await?, request, out).await };
    tokio::select! {
        result = run => result.map(|exit| exit as i32),
        _ = interrupt.wait() => Err(interrupted()),
    }
}

async fn send_files(
    endpoint: &Endpoint,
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
    // Keep the validated handles open. No connection is made until all pass.
    let mut uploads = Vec::with_capacity(paths.len());
    for (path, report) in paths.iter().zip(&mut reports) {
        match Upload::open(path, target) {
            Ok(upload) => uploads.push(upload),
            Err(error) => {
                let exit = report.fail(error);
                return out.uploads(&reports, exit);
            }
        }
    }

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
                upload.send(endpoint.connect().await?, out, report).await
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
    endpoint: &Endpoint,
    request: LocalApiRequest,
    out: &mut Output<'_>,
) -> Result<LocalApiResponse> {
    call(&mut endpoint.connect().await?, request, |event| {
        out.event(event)
    })
    .await
}

async fn virtual_network_status(
    endpoint: &Endpoint,
    out: &mut Output<'_>,
) -> Result<VirtualNetworkStatusDto> {
    let mut interrupt = Interrupt::new()?;
    let response = tokio::select! {
        result = rpc(endpoint, LocalApiRequest::VirtualNetworkStatus, out) => result?,
        _ = interrupt.wait() => return Err(interrupted()),
    };
    match response {
        LocalApiResponse::VirtualNetworkStatus { status } => Ok(status),
        _ => Err(CliError::failed(
            "daemon did not return virtual network status",
        )),
    }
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
    let edit = match (args.alias, args.operator, args.clear_operator) {
        (Some(alias), None, false) => ConfigEdit::SetAlias { alias },
        (None, Some(operator), false) => ConfigEdit::SetOperator { operator },
        (None, None, true) => ConfigEdit::ClearOperator {},
        _ => return Err(CliError::usage("specify exactly one setting to change")),
    };
    Ok(LocalApiRequest::SetConfig(edit))
}

async fn route_offer_id(
    selection: OfferSelection,
    endpoint: &Endpoint,
    out: &mut Output<'_>,
) -> Result<DigestId> {
    if let Some(hex) = selection.offer.strip_prefix("offer:") {
        let id = hex
            .parse()
            .map_err(|_| CliError::usage("expected offer:<64 hex digits>"))?;
        if selection.provider.is_none() {
            return Ok(id);
        }
    }
    let status = virtual_network_status(endpoint, out).await?;
    select_route_offer(&selection, &status)
}

fn select_route_offer(
    selection: &OfferSelection,
    status: &VirtualNetworkStatusDto,
) -> Result<DigestId> {
    let provider = selection
        .provider
        .as_deref()
        .map(|name| vnet_peer(name, &status.peers))
        .transpose()?;
    let exact = selection.offer.strip_prefix("offer:");
    let digest: Option<DigestId> = exact.unwrap_or(&selection.offer).parse().ok();
    let mut matched = None;
    for route in &status.routes {
        for offer in &route.offers {
            if offer.approval == SubnetOfferApproval::Withdrawn
                || provider.is_some_and(|id| offer.provider != id)
            {
                continue;
            }
            let logical = offer.route_id.as_deref().unwrap_or(&route.route_id);
            if digest != Some(offer.offer_id) && !(exact.is_none() && logical == selection.offer) {
                continue;
            }
            if matched.is_some_and(|id| id != offer.offer_id) {
                return Err(CliError::remote(
                    LocalApiErrorCode::AmbiguousPeer,
                    "ambiguous route offers; use offer:<digest> or --provider <PEER>".into(),
                ));
            }
            matched = Some(offer.offer_id);
        }
    }
    matched.ok_or_else(|| {
        CliError::remote(
            LocalApiErrorCode::NotFound,
            "no matching route offer; check the route ID and provider".into(),
        )
    })
}

async fn vnet_peer_snapshot<'a>(
    endpoint: &Endpoint,
    out: &mut Output<'_>,
    names: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<PeerVirtualIpDto>> {
    if names
        .into_iter()
        .any(|name| name.parse::<VerifyingKeyId>().is_err())
    {
        Ok(virtual_network_status(endpoint, out).await?.peers)
    } else {
        Ok(Vec::new())
    }
}

fn vnet_peer(name: &str, peers: &[PeerVirtualIpDto]) -> Result<VerifyingKeyId> {
    if let Ok(peer) = name.parse() {
        return Ok(peer);
    }
    let mut matches = peers.iter().filter(|peer| peer.alias == name);
    match (matches.next(), matches.next()) {
        (Some(peer), None) => Ok(peer.peer),
        (None, _) => Err(CliError::remote(
            LocalApiErrorCode::NotFound,
            format!("unknown virtual network peer {name:?}; use a signing-key ID"),
        )),
        _ => Err(CliError::remote(
            LocalApiErrorCode::AmbiguousPeer,
            format!("multiple virtual network peers match {name:?}; use a signing-key ID"),
        )),
    }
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

async fn acl_rule_request(
    target: VirtualAclTarget,
    spec: &str,
    subnet: bool,
    endpoint: &Endpoint,
    out: &mut Output<'_>,
) -> Result<LocalApiRequest> {
    let rule = parse_virtual_acl_rule(spec, subnet)?;
    let peers = vnet_peer_snapshot(
        endpoint,
        out,
        target.provider.as_deref().into_iter().chain([rule.peer]),
    )
    .await?;
    let provider = target
        .provider
        .as_deref()
        .map(|name| vnet_peer(name, &peers))
        .transpose()?;
    let peer = vnet_peer(rule.peer, &peers)?;
    let effect = (!target.clear).then_some(rule.effect);
    let selector = rule.selector;
    Ok(match rule.subnet {
        None => LocalApiRequest::SetVirtualIpRule {
            provider,
            peer,
            selector,
            effect,
        },
        Some((route_id, prefix)) => LocalApiRequest::SetSubnetRule {
            provider,
            route_id: route_id.into(),
            peer,
            sub_prefix: prefix.map(|prefix| prefix.to_string()),
            selector,
            effect,
        },
    })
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
    // A replacement request can retire the source even if the caller disconnects.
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

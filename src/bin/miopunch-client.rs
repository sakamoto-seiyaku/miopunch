//! Minimal non-UI host for the public NativeClient operations.
#![recursion_limit = "256"]

use miopunch_native_probe::{
    client_host::{ClientHost, HostLease},
    native_client::{ClientError, ClientInvitation, NativeClient},
    native_pairing::NativePairing,
};
use serde_json::{Value, json};
use std::{io::Write, net::Ipv4Addr, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    task::JoinSet,
};

use miopunch_native_probe::client_commands::{
    Command, Request, read_invitation, read_password_file, read_recovery_card, save_invitation,
    save_private, status,
};

fn write_value(output: &mut impl Write, value: &Value) -> std::io::Result<()> {
    writeln!(output, "{value}")?;
    output.flush()
}

fn emit(value: Value) -> std::io::Result<()> {
    write_value(&mut std::io::stdout().lock(), &value)
}

enum ControlInput {
    Eof,
    Invalid,
    Request(Request),
}
async fn read_control(
    input: &mut BufReader<tokio::io::Stdin>,
) -> Result<ControlInput, ClientError> {
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let bytes = input.fill_buf().await?;
        if bytes.is_empty() {
            break;
        }
        let consumed = bytes
            .iter()
            .position(|b| *b == b'\n')
            .map(|n| n + 1)
            .unwrap_or(bytes.len());
        let end = bytes[consumed - 1] == b'\n';
        if line.len() + consumed <= 65536 && !oversized {
            line.extend_from_slice(&bytes[..consumed]);
        } else {
            oversized = true;
        }
        input.consume(consumed);
        if end {
            break;
        }
    }
    if line.is_empty() && !oversized {
        return Ok(ControlInput::Eof);
    }
    if !oversized {
        if let Ok(request) = serde_json::from_slice::<Request>(&line) {
            return Ok(ControlInput::Request(request));
        }
    }
    Ok(ControlInput::Invalid)
}

async fn pairing_host(
    pairing: NativePairing,
    input: &mut BufReader<tokio::io::Stdin>,
) -> Result<Option<NativeClient>, ClientError> {
    emit(
        json!({"event":"ready","status":{"node":pairing.information().receiver().to_string(),"stage":"Pairing"},"address":pairing.information().address()}),
    )?;
    loop {
        let request = match read_control(input).await? {
            ControlInput::Eof => {
                pairing.close().await?;
                return Ok(None);
            }
            ControlInput::Invalid => {
                emit(json!({"id":null,"ok":false,"error":"invalid_command"}))?;
                continue;
            }
            ControlInput::Request(request) => request,
        };
        if matches!(request.command, Command::Stop) {
            pairing.close().await?;
            emit(json!({"id":request.id,"ok":true,"result":{"stopped":true}}))?;
            return Ok(None);
        }
        if let Command::FinishPairing { path } = request.command {
            if pairing.received().await {
                let result = save_invitation(&path, &pairing.invitation().await?);
                if result.is_ok() {
                    let client = pairing.join(Ipv4Addr::UNSPECIFIED).await?;
                    emit(
                        json!({"id":request.id,"ok":true,"result":{"status":status(&client).await,"address":client.address()}}),
                    )?;
                    return Ok(Some(client));
                }
            }
            emit(json!({"id":request.id,"ok":false,"error":"operation_failed"}))?;
            continue;
        }
        let result = match request.command {
            Command::PairingInformation { path } => {
                save_private(&path, &pairing.information().encode()?)
            }
            Command::PairingStatus => Ok(json!({"invitation_saved":pairing.received().await})),
            _ => Err("not a pairing operation".into()),
        };
        match result {
            Ok(value) => emit(json!({"id":request.id,"ok":true,"result":value}))?,
            Err(_) => emit(json!({"id":request.id,"ok":false,"error":"operation_failed"}))?,
        }
    }
}
fn configuration(
    path: &str,
) -> Result<miopunch_native_probe::resources::ResourceConfig, ClientError> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

#[cfg(windows)]
fn main() -> Result<(), ClientError> {
    // The native command dispatcher needs room on both the block_on thread
    // and Tokio workers. Match the Windows desktop node's stack size.
    const NODE_STACK_SIZE: usize = 8 * 1024 * 1024;
    std::thread::Builder::new()
        .name("main".into())
        .stack_size(NODE_STACK_SIZE)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(NODE_STACK_SIZE)
                .enable_all()
                .build()?
                .block_on(run())
        })?
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(not(windows))]
fn main() -> Result<(), ClientError> {
    run()
}

#[cfg_attr(not(windows), tokio::main)]
async fn run() -> Result<(), ClientError> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    #[cfg(target_os = "linux")]
    if let [action, directory, socket] = args.as_slice() {
        if action == "serve" {
            return miopunch_native_probe::headless_host::serve(
                directory.as_ref(),
                socket.as_ref(),
            )
            .await;
        }
    }
    let password_path = if args.first().is_some_and(|action| {
        matches!(
            action.as_str(),
            "prepare-replacement" | "retry-replacement" | "restore" | "recover"
                | "export-recovery-card" | "inspect-recovery-card"
        )
    }) {
        if args.len() < 3 || args[args.len() - 2] != "--password-file" {
            return Err("this command requires --password-file <PATH>".into());
        }
        let path = args.pop();
        args.pop();
        path
    } else {
        None
    };
    if let [action, card] = args.as_slice() {
        if action == "inspect-recovery-card" {
            let card = read_recovery_card(card, password_path.as_deref())?;
            let anchor = card.anchor();
            emit(json!({"network":anchor.root.to_string(),"genesis":anchor.genesis.to_string()}))?;
            return Ok(());
        }
    }
    // Every application entry that reads/mutates a node participates in the
    // same lease, including pairing and offline replacement operations.
    let owns_directory = match args.as_slice() {
        [action, _] => matches!(action.as_str(), "create" | "open" | "pair"),
        [action, _, _] => matches!(
            action.as_str(),
            "create"
                | "pair"
                | "join"
                | "join-guest"
                | "resume"
                | "restore"
                | "prepare-replacement"
                | "retry-replacement"
                | "export-recovery-card"
                | "finalize-replacement"
        ),
        [action, _, _, _] => matches!(
            action.as_str(),
            "join" | "join-guest" | "recover" | "abort-replacement"
        ),
        _ => false,
    };
    #[cfg(windows)]
    if let [action, target, _] = args.as_slice()
        && action == "restore"
    {
        // The standalone command has no verified SCM machine-state guard.
        // Check before HostLease creates the parent or its sibling lock.
        miopunch_native_probe::windows_service::config::reject_machine_state_output(
            std::path::Path::new(target),
        )?;
    }
    let directory_lease = if owns_directory {
        let lease = miopunch_native_probe::client_host::HostLease::acquire(&args[1])?;
        args[1] = lease
            .directory()
            .to_str()
            .ok_or("node directory is not UTF-8")?
            .to_owned();
        Some(lease)
    } else {
        None
    };
    if let [action, source, path] = args.as_slice() {
        match action.as_str() {
            "prepare-replacement" | "retry-replacement" | "export-recovery-card" => {
                let passphrase =
                    read_password_file(password_path.as_deref().ok_or("password file required")?)?;
                let result = match action.as_str() {
                    "prepare-replacement" => {
                        NativeClient::open(source, Ipv4Addr::UNSPECIFIED)
                            .await?
                            .prepare_node_replacement(path, &passphrase)
                            .await?
                    }
                    "retry-replacement" => {
                        NativeClient::retry_node_replacement_backup(source, path, &passphrase)
                            .await?
                    }
                    _ => {
                        let client = NativeClient::open(source, Ipv4Addr::UNSPECIFIED).await?;
                        let saved = client.export_recovery_card_to(path, Some(&passphrase)).await;
                        let closed = client.close().await;
                        saved?;
                        closed?;
                        json!({"saved":true})
                    }
                };
                emit(result)?;
                return Ok(());
            }
            _ => {}
        }
    }
    if let [action, source, receipt] = args.as_slice() {
        if action == "finalize-replacement" {
            let receipt = serde_json::from_slice(&std::fs::read(receipt)?)?;
            emit(NativeClient::finalize_node_replacement(source, &receipt)?)?;
            return Ok(());
        }
    }
    if let [action, source, package, acknowledgement] = args.as_slice() {
        if action == "abort-replacement" && acknowledgement == "target-not-activated" {
            NativeClient::abort_node_replacement(source, package.parse()?, true)?;
            emit(json!({"source_resumption_authorized":true}))?;
            return Ok(());
        }
    }
    let mut input = BufReader::new(tokio::io::stdin());
    if args.first().is_some_and(|arg| arg == "pair") {
        let pairing = match args.as_slice() {
            [_, path] => {
                NativePairing::start(path, Ipv4Addr::UNSPECIFIED, Default::default()).await?
            }
            [_, path, resources] => {
                NativePairing::start(path, Ipv4Addr::UNSPECIFIED, configuration(resources)?).await?
            }
            _ => return Err("usage: miopunch-client pair DATA_DIR [RESOURCES_FILE]".into()),
        };
        let Some(client) = pairing_host(pairing, &mut input).await? else {
            return Ok(());
        };
        return run_client(
            client,
            directory_lease.ok_or("node directory lease missing")?,
            input,
            false,
        )
        .await;
    }
    let client = match args.as_slice() {
        [action, path, backup] if action == "restore" => {
            let passphrase =
                read_password_file(password_path.as_deref().ok_or("password file required")?)?;
            NativeClient::restore_node_replacement_from(
                backup,
                path,
                Ipv4Addr::UNSPECIFIED,
                &passphrase,
            )
            .await?
        }
        [action, path, card, contact] if action == "recover" => {
            let card = read_recovery_card(card, password_path.as_deref())?;
            let contact: iroh::EndpointAddr = serde_json::from_slice(&std::fs::read(contact)?)?;
            NativeClient::prepare_management_recovery(
                path,
                &card,
                contact.id,
                Ipv4Addr::UNSPECIFIED,
                Default::default(),
            )
            .await?
        }
        [action, path] if action == "create" => {
            NativeClient::create(path, Ipv4Addr::UNSPECIFIED).await?
        }
        [action, path] if action == "open" => {
            NativeClient::open(path, Ipv4Addr::UNSPECIFIED).await?
        }
        [action, path, invitation] if action == "join" => {
            NativeClient::join(path, &read_invitation(invitation)?, Ipv4Addr::UNSPECIFIED).await?
        }
        [action, path, invitation] if action == "join-guest" => {
            let invitation = miopunch_native_probe::service_policy::GuestInvitation::decode(
                &std::fs::read(invitation)?,
            )?;
            NativeClient::join_guest(path, &invitation, Ipv4Addr::UNSPECIFIED).await?
        }
        [action, path, invitation, resources] if action == "join-guest" => {
            let invitation = miopunch_native_probe::service_policy::GuestInvitation::decode(
                &std::fs::read(invitation)?,
            )?;
            NativeClient::join_guest_with_resources(
                path,
                &invitation,
                Ipv4Addr::UNSPECIFIED,
                configuration(resources)?,
            )
            .await?
        }
        [action, path, resources] if action == "create" => {
            NativeClient::create_with_resources(
                path,
                Ipv4Addr::UNSPECIFIED,
                configuration(resources)?,
            )
            .await?
        }
        [action, path, invitation, resources] if action == "join" => {
            NativeClient::join_with_resources(
                path,
                &read_invitation(invitation)?,
                Ipv4Addr::UNSPECIFIED,
                configuration(resources)?,
            )
            .await?
        }
        [action, path, invitation] if action == "resume" => {
            NativeClient::resume(path, &read_invitation(invitation)?, Ipv4Addr::UNSPECIFIED).await?
        }
        _ => {
            return Err(
                "usage: miopunch-client create|open DATA_DIR | join DATA_DIR INVITATION_FILE | \
                 prepare-replacement|retry-replacement DATA_DIR BACKUP --password-file PATH | \
                 restore DATA_DIR BACKUP --password-file PATH | \
                 recover DATA_DIR CARD CONTACT --password-file PATH | \
                 export-recovery-card DATA_DIR CARD --password-file PATH | \
                 inspect-recovery-card CARD --password-file PATH".into(),
            );
        }
    };
    run_client(
        client,
        directory_lease.ok_or("node directory lease missing")?,
        input,
        true,
    )
    .await
}
async fn run_client(
    client: NativeClient,
    directory_lease: HostLease,
    mut input: BufReader<tokio::io::Stdin>,
    ready: bool,
) -> Result<(), ClientError> {
    enum Ending {
        Stop(u64),
        Replace(Value),
    }
    if ready {
        emit(json!({"event":"ready","status":status(&client).await,"address":client.address()}))?;
    }
    let host = Arc::new(ClientHost::from_client(client, directory_lease));
    let mut observations = JoinSet::new();
    // Long-poll observations and Ping wait independently; other commands
    // retain their input order, including all ordinary mutations.
    // Match installed hosts' active-command capacity without an unbounded task list.
    const MAX_OBSERVATIONS: usize = 16;
    // Limit control input as well as network messages; malformed/oversized
    // commands cannot force an unbounded JSON-lines allocation.
    let result = async {
        loop {
            // Keep the same framing future across observation replies: dropping
            // read_control after it consumed a partial line would lose that input.
            let next = read_control(&mut input);
            tokio::pin!(next);
            let incoming = loop {
                tokio::select! {
                    result = observations.join_next(), if !observations.is_empty() => {
                        if let Some(response) = result { emit(response?)?; }
                    }
                    incoming = &mut next => break incoming?,
                }
            };
            let request = match incoming {
                ControlInput::Eof => break,
                ControlInput::Invalid => {
                    emit(json!({"id":null,"ok":false,"error":"invalid_command"}))?;
                    continue;
                }
                ControlInput::Request(request) => request,
            };
            if matches!(request.command, Command::Stop) {
                return Ok::<_, ClientError>(Some(Ending::Stop(request.id)));
            }
            if matches!(request.command, Command::ReplacementPrepare { .. }) {
                let mut response = host.dispatch_request(request).await;
                if !host.running().await {
                    if response["ok"] != true {
                        response["error"] = "replacement_export_failed_host_stopped".into();
                    }
                    return Ok(Some(Ending::Replace(response)));
                }
                emit(response)?;
                continue;
            }
            if matches!(
                request.command,
                Command::ObserveState { .. } | Command::Ping { .. }
            ) {
                if observations.len() >= MAX_OBSERVATIONS {
                    emit(json!({"id":request.id,"ok":false,"error":"host_busy"}))?;
                } else {
                    let host = host.clone();
                    observations.spawn(async move { host.dispatch_request(request).await });
                }
            } else {
                emit(host.dispatch_request(request).await)?;
            }
        }
        Ok(None)
    }
    .await;
    // A stop response is emitted only after the SDK and owned tasks close.
    let ending_response = match result {
        Ok(Some(Ending::Replace(response))) => Ok(Some(response)),
        other => host
            .stop()
            .await
            .and_then(|()| other)
            .map(|ending| match ending {
                Some(Ending::Stop(id)) => {
                    Some(json!({"id":id,"ok":true,"result":{"stopped":true}}))
                }
                _ => None,
            }),
    };
    while let Some(response) = observations.join_next().await {
        emit(response?)?;
    }
    if let Some(response) = ending_response? {
        emit(response)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_line_propagates_write_and_flush_errors() {
        let value = json!({"ok": true});
        let mut output = Vec::new();
        write_value(&mut output, &value).unwrap();
        assert_eq!(output, b"{\"ok\":true}\n");

        struct BrokenPipe;
        impl Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(
            write_value(&mut BrokenPipe, &value).unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }
}

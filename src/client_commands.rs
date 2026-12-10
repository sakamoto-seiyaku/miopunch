//! Shared trusted host operations; lifecycle ownership stays with the caller.
use crate::{
    admission_rotation::RotationProgress,
    forwarding::{Protocol, ServeRule, ServeWhitelist},
    manual_admission::AdmissionRequest,
    native_client::{
        ClientError, ClientInvitation, ClientStateSnapshot, ClientStatus, NativeClient,
    },
};
use miocube_types::{DigestId, EndpointAddress, NodeId, VerifyingKeyId};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
};
use zeroize::Zeroizing;

#[derive(Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
}
fn socket_wait() -> u64 {
    100
}
fn terminal_columns() -> u16 {
    80
}
fn terminal_rows() -> u16 {
    24
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    #[cfg(feature = "member-signaling-test-hooks")]
    TestMemberRelayCounts,
    WebEnable {
        targets: Vec<String>,
        #[serde(default)]
        trust_roots_pem: Vec<String>,
    },
    WebDisable,
    WebStatus,
    TerminalEnable {
        directory: String,
        #[serde(default)]
        distribution: Option<String>,
    },
    TerminalDisable,
    TerminalStatus,
    #[cfg(feature = "nat-lab-test-hooks")]
    TestInterruptTerminalControl {
        attachment: String,
    },
    #[cfg(feature = "nat-lab-test-hooks")]
    TestPingMemberPaths {
        peer: NodeId,
        stable: usize,
        paths: [u32; 2],
    },
    TerminalEnvironments,
    TerminalCreate {
        address: EndpointAddress,
    },
    TerminalList {
        address: EndpointAddress,
    },
    TerminalEnd {
        address: EndpointAddress,
        workspace: String,
    },
    TerminalAttach {
        address: EndpointAddress,
        workspace: String,
        #[serde(default = "terminal_columns")]
        columns: u16,
        #[serde(default = "terminal_rows")]
        rows: u16,
    },
    TerminalSend {
        attachment: String,
        message: crate::terminal::TerminalInput,
    },
    TerminalRead {
        attachment: String,
        #[serde(default = "socket_wait")]
        timeout_ms: u64,
    },
    TerminalDetach {
        attachment: String,
    },
    TerminalCancel {
        attachment: String,
    },
    WebSocketOpen {
        address: EndpointAddress,
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    WebSocketSend {
        socket: String,
        message: crate::web::WebSocketMessage,
    },
    WebSocketRead {
        socket: String,
        #[serde(default = "socket_wait")]
        timeout_ms: u64,
    },
    WebSocketClose {
        socket: String,
    },
    WebOpen {
        address: EndpointAddress,
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        body: String,
    },
    WebBegin {
        address: EndpointAddress,
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        body: String,
    },
    WebResult {
        job: String,
    },
    WebResponseBegin {
        address: EndpointAddress,
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        body: String,
    },
    WebResponseRead {
        job: String,
    },
    WebCancel {
        job: String,
    },
    ForwardEnable {
        protocol: crate::forwarding::Protocol,
        targets: Vec<std::net::SocketAddr>,
        #[serde(default)]
        allowed_peers: Vec<VerifyingKeyId>,
    },
    ForwardDisable {
        protocol: crate::forwarding::Protocol,
    },
    ForwardStart {
        address: EndpointAddress,
        protocol: crate::forwarding::Protocol,
        target: std::net::SocketAddr,
        bind: std::net::SocketAddr,
    },
    ForwardStop {
        task: String,
    },
    ForwardStatus,
    ForwardCancel {
        task: String,
    },
    ClipboardEnable,
    ClipboardDisable,
    ClipboardStatus,
    ReplacementPrepare {
        path: String,
        password_path: String,
    },
    ReplacementStatus,
    ReplacementComplete {
        address: EndpointAddress,
        receipt_path: String,
    },
    CustodyStatus,
    ManagementRecover {
        address: EndpointAddress,
    },
    ManagementRecoveryStatus,
    BeginAdmissionRotation {
        card_path: Option<String>,
        password_path: Option<String>,
    },
    ConfirmAdmissionRotation {
        rotation: String,
        card_path: Option<String>,
        password_path: Option<String>,
    },
    RotationProgress,
    BeginNetworkMigration {
        invitation_path: String,
    },
    MigrationProgress,
    ConfirmMigrationSourceExit {
        card_path: Option<String>,
        password_path: Option<String>,
    },
    CustodyPropose {
        recipient: VerifyingKeyId,
    },
    CustodyAccept {
        offer: DigestId,
    },
    CustodyTransfer {
        offer: DigestId,
        address: EndpointAddress,
    },
    CustodyCheck {
        #[serde(default)]
        addresses: Vec<EndpointAddress>,
    },
    CustodyStop {
        check: DigestId,
        #[serde(default)]
        force_without_confirmed_copy: bool,
    },
    GenesisPropose {
        action: crate::device_operation::DeviceAction,
        target: VerifyingKeyId,
    },
    DeviceOperations,
    GenesisConfirm {
        operation: DigestId,
        card_path: Option<String>,
        password_path: Option<String>,
    },
    GenesisRequest {
        operation: DigestId,
        address: EndpointAddress,
    },
    GenesisResult {
        operation: DigestId,
        address: EndpointAddress,
    },
    DeviceExecute {
        operation: DigestId,
    },
    ExportRecoveryCard {
        path: String,
        password_path: Option<String>,
    },
    AcknowledgeRecoverySaved,
    InspectRecoveryCard {
        path: String,
        password_path: Option<String>,
    },
    Status,
    StateSnapshot,
    SetDeviceDisplayName {
        display_name: String,
    },
    #[cfg(feature = "replica-test-hooks")]
    InterruptAdmission {
        after: String,
    },
    #[cfg(feature = "replica-test-hooks")]
    InterruptMigrationAfterAuthorization,
    #[cfg(feature = "replica-test-hooks")]
    MigrationControlOnly {
        enabled: bool,
    },
    ObserveState {
        after: String,
    },
    Address,
    Invite {
        path: String,
        #[serde(default)]
        text: bool,
    },
    PairingInformation {
        path: String,
    },
    PairingStatus,
    FinishPairing {
        path: String,
    },
    DeliverInvitation {
        pairing_path: String,
        invitation_path: String,
    },
    IssuePrecode {
        path: String,
        seconds: u64,
        max_uses: Option<u64>,
    },
    RevokePrecode {
        path: String,
    },
    PrecodeStatus {
        path: String,
    },
    Request {
        path: Option<String>,
        #[serde(default)]
        authorization_only: bool,
    },
    Requests,
    AdmissionHistory,
    Reject {
        applicant: String,
        request_id: String,
    },
    NewManualAttempt {
        path: Option<String>,
    },
    NewRejoinAttempt {
        path: String,
    },
    Approve {
        applicant: String,
        request_id: String,
    },
    Ping {
        address: EndpointAddress,
    },
    FilesEnable {
        directory: String,
    },
    FilesDisable,
    FilesStatus,
    ServiceStatus,
    ServiceRule {
        provider: VerifyingKeyId,
        service: crate::service_policy::Service,
        previous: Option<DigestId>,
        rule: crate::service_policy::ServiceRule,
    },
    ServiceSync {
        address: EndpointAddress,
    },
    CheckMembershipRemoval {
        address: EndpointAddress,
    },
    GuestIssue {
        #[serde(default)]
        service: Option<crate::service_policy::Service>,
        path: String,
        provider: EndpointAddress,
        seconds: u64,
    },
    GuestRedeem,
    GuestStatus,
    GuestEnd,
    GuestRevoke {
        invitation: DigestId,
    },
    FileApprove {
        task: String,
    },
    FileReject {
        task: String,
    },
    FileSend {
        address: EndpointAddress,
        path: String,
    },
    FileContinue {
        task: String,
        path: Option<std::path::PathBuf>,
    },
    #[cfg(feature = "nat-lab-test-hooks")]
    FileCut {
        task: String,
    },
    #[cfg(feature = "nat-lab-test-hooks")]
    FileCutAfter {
        name: String,
        after: u64,
        permanent: bool,
    },
    FileShareSend {
        peer: NodeId,
        paths: Vec<std::path::PathBuf>,
    },
    FileSharesStatus,
    FileShareCancel {
        group: u64,
    },
    FileAbandon {
        task: String,
    },
    FileClearPartial {
        task: String,
    },
    FileCheckResult {
        task: String,
    },
    FileCancel {
        task: String,
    },
    FileDisconnect {
        task: String,
    },
    #[cfg(feature = "nat-lab-test-hooks")]
    FileDropReply {
        name: String,
        reply: crate::file_transfer::TestReply,
    },
    Stop,
}
pub fn read_invitation(path: &str) -> Result<ClientInvitation, ClientError> {
    Ok(ClientInvitation::decode(&std::fs::read(path)?)?)
}
pub fn save_invitation(path: &str, invitation: &ClientInvitation) -> Result<Value, ClientError> {
    save_private(path, &invitation.encode()?)
}
pub fn save_private(path: &str, bytes: &[u8]) -> Result<Value, ClientError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(json!({"saved":true}))
}
pub async fn status(client: &NativeClient) -> Value {
    let status = client.status().await;
    let guest = client.guest_status().await.ok().flatten();
    status_json(status, guest)
}

fn status_json(status: ClientStatus, guest: Option<Value>) -> Value {
    let mut result = json!({"node":status.node.node_id.to_string(), "network":status.node.anchor.root.to_string(),
        "genesis":status.node.anchor.genesis.to_string(),
        "stage":if !status.recovery_saved {"AwaitingRecoverySave".into()} else if !status.replacement_ready {"RestoringAuthorization".into()} else if status.membership_ended {"Removed".into()} else if status.manual_rejected {"Rejected".into()} else {format!("{:?}",status.admission)},
        "automatic_retry":!status.manual_rejected && !status.membership_ended,
        "admission_attempt":status.admission_attempt.map(|attempt| attempt.public_json()),
        "recovery_exported":status.recovery_exported, "recovery_saved":status.recovery_saved,
        "replacement_ready":status.replacement_ready, "records":status.node.applied_count,
        "members":status.node.members.iter().map(|(key,role)| crate::device_name::with_display_name(
            json!({"node":key.to_string(),"role":if *role == p2panda_auth::Access::manage() {"admin"} else {"member"}}),
            status.member_display_names.get(key).map(String::as_str),
        )).collect::<Vec<_>>()});
    if let Some(guest) = guest {
        if status.replacement_ready && status.recovery_saved {
            result["stage"] = guest["stage"].clone();
        }
        result["guest"] = guest;
        result["members"] = json!([]);
    }
    crate::device_name::with_display_name(result, status.display_name.as_deref())
}

fn state_snapshot_json(snapshot: ClientStateSnapshot) -> Value {
    json!({"cursor":snapshot.cursor.to_string(),"status":status_json(snapshot.status, None),
        "pending_admissions":snapshot.pending_admissions.iter().map(|request| admission_request_json(
            request, snapshot.admission_display_names.get(&request.applicant).map(String::as_str),
        )).collect::<Vec<_>>(),
        "admission_history":snapshot.admission_history.iter().map(|entry| crate::device_name::with_display_name(
            entry.public_json(), snapshot.admission_display_names.get(&entry.applicant).map(String::as_str),
        )).collect::<Vec<_>>(),
        "admission_rotation":snapshot.admission_rotation.map(rotation_progress_json),
        "network_migration":snapshot.network_migration.map(|progress| progress.public_json()),
        "device_operations":snapshot.device_operations})
}

fn rotation_progress_json(progress: RotationProgress) -> Value {
    progress.public_json()
}

const MAX_PASSPHRASE_BYTES: usize = 4096;

/// Read a passphrase from a local file, stripping only trailing CR/LF.
pub fn read_password_file(path: &str) -> Result<Zeroizing<String>, ClientError> {
    const FILE_LIMIT: usize = MAX_PASSPHRASE_BYTES + 2;
    let not_regular =
        || io::Error::new(io::ErrorKind::InvalidInput, "password file must be a regular file");
    let too_large = || io::Error::new(io::ErrorKind::InvalidData, "password file is too large");
    let is_regular = |metadata: &fs::Metadata| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return false;
            }
        }
        metadata.is_file()
    };

    if !is_regular(&fs::symlink_metadata(path)?) {
        return Err(not_regular().into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    // The path can change between the metadata check and open.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use rustix::fs::OFlags;
        options.custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !is_regular(&metadata) {
        return Err(not_regular().into());
    }
    if metadata.len() > FILE_LIMIT as u64 {
        return Err(too_large().into());
    }

    // At most one extra byte is needed to detect growth after the size check.
    let mut bytes = Zeroizing::new([0; FILE_LIMIT + 1]);
    let mut length = 0;
    while length < bytes.len() {
        match file.read(&mut bytes[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    if length > FILE_LIMIT {
        return Err(too_large().into());
    }
    let passphrase = std::str::from_utf8(&bytes[..length])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "password file must be UTF-8"))?
        .trim_end_matches(['\r', '\n']);
    if passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err(too_large().into());
    }
    crate::encrypted_envelope::validate_passphrase(passphrase)?;
    Ok(Zeroizing::new(passphrase.to_owned()))
}

/// Read and validate an encrypted file card without exposing its credential.
pub fn read_recovery_card(
    path: &str,
    password_path: Option<&str>,
) -> Result<crate::recovery_card::RecoveryCard, ClientError> {
    let passphrase = read_password_file(password_path.ok_or("password file required")?)?;
    let text = Zeroizing::new(std::fs::read_to_string(path)?);
    Ok(crate::recovery_card::RecoveryCard::import(&text, Some(&passphrase))?)
}

async fn load_recovery_card(
    path: String,
    password_path: Option<String>,
) -> Result<crate::recovery_card::RecoveryCard, ClientError> {
    tokio::task::spawn_blocking(move || read_recovery_card(&path, password_path.as_deref())).await?
}

async fn read_optional_recovery_card(
    card_path: Option<String>,
    password_path: Option<String>,
) -> Result<Option<crate::recovery_card::RecoveryCard>, ClientError> {
    let Some(path) = card_path else {
        if password_path.is_some() {
            return Err("card path required".into());
        }
        return Ok(None);
    };
    Ok(Some(load_recovery_card(path, password_path).await?))
}

async fn enable_forwarding(
    client: &NativeClient,
    protocol: Protocol,
    targets: Vec<std::net::SocketAddr>,
    allowed_peers: Vec<VerifyingKeyId>,
) -> Result<Value, ClientError> {
    use std::collections::{BTreeMap, BTreeSet};

    if targets.is_empty() || targets.len() > 32 {
        return Err("invalid forwarding targets".into());
    }
    let peers = allowed_peers
        .into_iter()
        .map(crate::protocol_types::verifying_key)
        .collect::<Result<BTreeSet<_>, _>>()?;
    let current = client.serve_whitelist();
    let serve_protocol = protocol.into();
    let (active, mut rules): (Vec<_>, Vec<_>) = current
        .rules()
        .iter()
        .cloned()
        .partition(|rule| rule.protocol == serve_protocol);
    let mut active: BTreeMap<_, _> = active.into_iter().map(|rule| (rule.target, rule)).collect();
    for target in targets.into_iter().collect::<BTreeSet<_>>() {
        let mut rule = active.remove(&target).unwrap_or_else(|| {
            ServeRule::new(
                format!("{protocol:?}/{target}"),
                target.to_string(),
                target,
                serve_protocol,
            )
        });
        rule.enabled = true;
        rule.allowed_peers.clone_from(&peers);
        rules.push(rule);
    }
    client
        .set_serve_whitelist(ServeWhitelist::try_from(rules)?)
        .await?;
    // Install the requested peer and target grants before opening the master
    // switch, so a preceding disable cannot briefly re-enable old grants.
    client.set_forwarding_master(protocol, true).await
}

fn admission_request_json(request: &AdmissionRequest, name: Option<&str>) -> Value {
    crate::device_name::with_display_name(
        json!({"applicant":request.applicant.to_string(),"request_id":hex::encode(request.request_id)}),
        name,
    )
}
pub async fn dispatch(client: &NativeClient, command: Command) -> Result<Value, ClientError> {
    use crate::protocol_types::{digest, endpoint_address, endpoint_id, verifying_key};

    match command {
        #[cfg(feature = "replica-test-hooks")]
        Command::InterruptAdmission { after } => {
            use crate::management_store::RecordCheckpoint;
            let observer: fn(RecordCheckpoint) = match after.as_str() {
                "secret_saved" => |checkpoint| {
                    if checkpoint == RecordCheckpoint::SecretSaved {
                        std::process::exit(86);
                    }
                },
                "receipt_saved_before_reply" => |checkpoint| {
                    if checkpoint == RecordCheckpoint::DeliveryComplete {
                        std::process::exit(86);
                    }
                },
                "observe_receipt_saved" => |checkpoint| {
                    if checkpoint == RecordCheckpoint::DeliveryComplete {
                        eprintln!("admission receipt committed");
                    }
                },
                "observe_receipt_settled" => |checkpoint| {
                    if checkpoint == RecordCheckpoint::AdmissionReceiptSettled {
                        eprintln!("admission receipt settled");
                    }
                },
                "observe_receipt_timeout" => |checkpoint| {
                    if checkpoint == RecordCheckpoint::AdmissionReceiptTimedOut {
                        eprintln!("admission receipt timed out");
                    }
                },
                _ => return Err("unknown admission checkpoint".into()),
            };
            client
                .runtime()
                .node
                .lock()
                .await
                .store
                .set_checkpoint_observer(observer);
            Ok(json!({"armed":true}))
        }
        #[cfg(feature = "replica-test-hooks")]
        Command::InterruptMigrationAfterAuthorization => {
            use crate::management_store::RecordCheckpoint;
            client.migration_checkpoint(|checkpoint| {
                if checkpoint == RecordCheckpoint::AuthorizationSaved {
                    std::process::exit(86);
                }
            });
            Ok(json!({"armed":true}))
        }
        #[cfg(feature = "replica-test-hooks")]
        Command::MigrationControlOnly { enabled } => {
            use crate::{
                admission_gate::{ADMISSION_REQUEST_ALPN, PRECODE_REQUEST_ALPN},
                connection_coordinator::ADMISSION_RECEIPT_ALPN,
            };
            client
                .runtime()
                .node
                .lock()
                .await
                .gate
                .restrict_lifecycle(enabled.then(|| {
                    [
                        ADMISSION_REQUEST_ALPN.to_vec(),
                        PRECODE_REQUEST_ALPN.to_vec(),
                        ADMISSION_RECEIPT_ALPN.to_vec(),
                    ]
                    .into_iter()
                    .collect()
                }));
            Ok(json!({"enabled":enabled}))
        }
        Command::TerminalEnable {
            directory,
            distribution,
        } => {
            client
                .enable_terminal(crate::terminal::TerminalProvider {
                    directory,
                    distribution,
                })
                .await
        }
        Command::TerminalDisable => client.disable_terminal().await,
        #[cfg(feature = "member-signaling-test-hooks")]
        Command::TestMemberRelayCounts => Ok(json!({"counts":client.test_member_relay_counts()})),
        Command::TerminalStatus => Ok(client.terminal_status()),
        #[cfg(feature = "nat-lab-test-hooks")]
        Command::TestInterruptTerminalControl { attachment } => {
            Ok(json!({"interrupted":client.test_interrupt_terminal_control(&attachment)}))
        }
        #[cfg(feature = "nat-lab-test-hooks")]
        Command::TestPingMemberPaths {
            peer,
            stable,
            paths,
        } => {
            let connection = client.test_member_connection(endpoint_id(peer)?).await?;
            if connection.stable_id() != stable || paths[0] == paths[1] {
                return Err("expected two distinct paths on the original connection".into());
            }
            let candidates = connection.paths();
            let [first, second] = paths;
            let first = candidates
                .get(first.into())
                .ok_or("fixture path is closed")?;
            let second = candidates
                .get(second.into())
                .ok_or("fixture path is closed")?;
            let verified = [&first, &second];
            let mut sent = [0; 2];
            for (index, path) in verified.into_iter().enumerate() {
                let stats = path.stats();
                if !path.is_ip() || stats.acknowledgment.is_none() {
                    return Err("fixture path is not a verified UDP path".into());
                }
                sent[index] = stats.frame_tx.ping;
            }
            for path in verified {
                path.test_ping()?;
            }
            Ok(json!({ "connection": stable, "paths": paths, "ping_tx_before": sent }))
        }
        Command::TerminalEnvironments => client.terminal_environments().await,
        Command::TerminalCreate { address } => {
            client
                .request_terminal(
                    endpoint_address(address)?,
                    crate::terminal::TerminalRequest::Create,
                )
                .await
        }
        Command::TerminalList { address } => {
            client
                .request_terminal(
                    endpoint_address(address)?,
                    crate::terminal::TerminalRequest::List,
                )
                .await
        }
        Command::TerminalEnd { address, workspace } => {
            client
                .request_terminal(
                    endpoint_address(address)?,
                    crate::terminal::TerminalRequest::End { workspace },
                )
                .await
        }
        Command::TerminalAttach {
            address,
            workspace,
            columns,
            rows,
        } => {
            client
                .attach_terminal(endpoint_address(address)?, workspace, columns, rows)
                .await
        }
        Command::TerminalSend {
            attachment,
            message,
        } => {
            client.send_terminal(&attachment, message).await?;
            Ok(json!({"queued":true}))
        }
        Command::TerminalRead {
            attachment,
            timeout_ms,
        } => {
            client
                .read_terminal(&attachment, std::time::Duration::from_millis(timeout_ms))
                .await
        }
        Command::TerminalDetach { attachment } => client.detach_terminal(&attachment).await,
        Command::TerminalCancel { attachment } => client.cancel_terminal(&attachment).await,
        Command::WebEnable {
            targets,
            trust_roots_pem,
        } => client.enable_web(targets, trust_roots_pem).await,
        Command::WebDisable => client.disable_web().await,
        Command::WebStatus => Ok(client.web_status()),
        Command::WebResult { job } => client.web_request_result(&job),
        Command::WebResponseRead { job } => client.read_web_response(&job).await,
        Command::WebCancel { job } => client.cancel_web_request(&job).await,
        Command::WebResponseBegin {
            address,
            url,
            method,
            headers,
            body,
        } => {
            use base64::Engine;
            client
                .begin_web_response(
                    endpoint_address(address)?,
                    crate::web::WebRequest {
                        url,
                        method: method.unwrap_or_else(|| "GET".into()),
                        headers,
                        body: base64::engine::general_purpose::STANDARD.decode(body)?,
                    },
                )
                .await
        }
        Command::WebBegin {
            address,
            url,
            method,
            headers,
            body,
        } => {
            use base64::Engine;
            let request = crate::web::WebRequest {
                url,
                method: method.unwrap_or_else(|| "GET".into()),
                headers,
                body: base64::engine::general_purpose::STANDARD.decode(body)?,
            };
            client
                .begin_web_request(endpoint_address(address)?, request)
                .await
        }
        Command::WebSocketOpen {
            address,
            url,
            headers,
        } => {
            client
                .open_web_socket(endpoint_address(address)?, url, headers)
                .await
        }
        Command::WebSocketSend { socket, message } => {
            client.send_web_socket(&socket, message).await?;
            Ok(json!({"queued":true}))
        }
        Command::WebSocketRead { socket, timeout_ms } => {
            client
                .read_web_socket(&socket, std::time::Duration::from_millis(timeout_ms))
                .await
        }
        Command::WebSocketClose { socket } => client.close_web_socket(&socket).await,
        Command::WebOpen {
            address,
            url,
            method,
            headers,
            body,
        } => {
            use base64::Engine;
            let request = crate::web::WebRequest {
                url,
                method: method.unwrap_or_else(|| "GET".into()),
                headers,
                body: base64::engine::general_purpose::STANDARD.decode(body)?,
            };
            Ok(serde_json::to_value(
                client
                    .request_web(endpoint_address(address)?, request)
                    .await?,
            )?)
        }
        Command::ForwardEnable {
            protocol,
            targets,
            allowed_peers,
        } => enable_forwarding(client, protocol, targets, allowed_peers).await,
        Command::ForwardDisable { protocol } => client.disable_forwarding(protocol).await,
        Command::ForwardStart {
            address,
            protocol,
            target,
            bind,
        } => {
            client
                .start_forwarding(endpoint_address(address)?, protocol, target, bind)
                .await
        }
        Command::ForwardStop { task } => client.stop_forwarding(&task).await,
        Command::ForwardStatus => Ok(client.forwarding_status()),
        Command::ForwardCancel { task } => {
            client.cancel_forwarding_flow(&task).await?;
            Ok(client.forwarding_status())
        }
        Command::ClipboardEnable => client.enable_clipboard().await,
        Command::ClipboardDisable => {
            client.disable_clipboard().await?;
            client.clipboard_status().await
        }
        Command::ClipboardStatus => client.clipboard_status().await,
        Command::ReplacementPrepare { .. } => {
            Err("replacement export consumes the running host".into())
        }
        Command::ReplacementStatus => client.node_replacement_status().await,
        Command::ReplacementComplete {
            address,
            receipt_path,
        } => {
            let result = client
                .complete_node_replacement(endpoint_address(address)?)
                .await?;
            let bytes = serde_json::to_vec(&result["receipt"])?;
            if std::path::Path::new(&receipt_path).exists() {
                if std::fs::read(&receipt_path)? != bytes {
                    return Err("another receipt already exists".into());
                }
            } else {
                save_private(&receipt_path, &bytes)?;
            }
            Ok(result)
        }
        Command::ManagementRecover { address } => {
            client
                .restore_management_authority(endpoint_address(address)?)
                .await
        }
        Command::ManagementRecoveryStatus => client.management_recovery_status().await,
        Command::BeginAdmissionRotation {
            card_path,
            password_path,
        } => {
            let card = read_optional_recovery_card(card_path, password_path).await?;
            Ok(rotation_progress_json(
                client.begin_admission_rotation(card.as_ref()).await?,
            ))
        }
        Command::ConfirmAdmissionRotation {
            rotation,
            card_path,
            password_path,
        } => {
            let mut id = [0; 16];
            hex::decode_to_slice(rotation, &mut id)?;
            let card = read_optional_recovery_card(card_path, password_path).await?;
            Ok(rotation_progress_json(
                client.confirm_admission_rotation(id, card.as_ref()).await?,
            ))
        }
        Command::RotationProgress => Ok(client
            .rotation_progress()
            .await?
            .map_or(Value::Null, rotation_progress_json)),
        Command::CustodyStatus => client.credential_custody().await,
        Command::CustodyPropose { recipient } => {
            client
                .propose_credential_custody(verifying_key(recipient)?)
                .await
        }
        Command::CustodyAccept { offer } => client.accept_credential_custody(digest(offer)).await,
        Command::CustodyTransfer { offer, address } => {
            client
                .transfer_credential_custody(digest(offer), endpoint_address(address)?)
                .await
        }
        Command::CustodyCheck { addresses } => {
            let addresses = addresses
                .into_iter()
                .map(endpoint_address)
                .collect::<Result<_, _>>()?;
            client.check_other_credential_custodians(addresses).await
        }
        Command::CustodyStop {
            check,
            force_without_confirmed_copy,
        } => {
            client
                .stop_credential_custody(digest(check), force_without_confirmed_copy)
                .await
        }
        Command::GenesisPropose { action, target } => {
            client
                .propose_device_operation(action, verifying_key(target)?)
                .await
        }
        Command::DeviceOperations => client.device_operations().await,
        Command::GenesisConfirm {
            operation,
            card_path,
            password_path,
        } => {
            if let Some(card) = read_optional_recovery_card(card_path, password_path).await? {
                client
                    .confirm_device_operation_offline(digest(operation), &card)
                    .await
            } else {
                client.confirm_device_operation(digest(operation)).await
            }
        }
        Command::GenesisRequest { operation, address } => {
            client
                .request_device_confirmation(digest(operation), endpoint_address(address)?)
                .await
        }
        Command::GenesisResult { operation, address } => {
            client
                .collect_device_result(digest(operation), endpoint_address(address)?)
                .await
        }
        Command::DeviceExecute { operation } => {
            client.execute_device_operation(digest(operation)).await
        }
        Command::ExportRecoveryCard {
            path,
            password_path,
        } => {
            let password_path = password_path.ok_or("password file required")?;
            let password =
                tokio::task::spawn_blocking(move || read_password_file(&password_path)).await??;
            client
                .export_recovery_card_to(&path, Some(&password))
                .await?;
            Ok(json!({"saved":true}))
        }
        Command::AcknowledgeRecoverySaved => {
            client.acknowledge_recovery_saved().await?;
            Ok(json!({"saved_acknowledged":true}))
        }
        Command::InspectRecoveryCard {
            path,
            password_path,
        } => {
            let card = load_recovery_card(path, password_path).await?;
            Ok(
                json!({"network":card.anchor().root.to_string(),"genesis":card.anchor().genesis.to_string()}),
            )
        }
        Command::Status => Ok(status(client).await),
        Command::BeginNetworkMigration { invitation_path } => Ok(client
            .begin_network_migration(&read_invitation(&invitation_path)?)
            .await?
            .public_json()),
        Command::MigrationProgress => Ok(json!(
            client
                .migration_progress()
                .map(|progress| progress.public_json())
        )),
        Command::ConfirmMigrationSourceExit {
            card_path,
            password_path,
        } => {
            let card = read_optional_recovery_card(card_path, password_path).await?;
            Ok(client
                .confirm_migration_source_exit(card.as_ref())
                .await?
                .public_json())
        }
        Command::StateSnapshot => Ok(state_snapshot_json(client.state_snapshot().await?)),
        Command::SetDeviceDisplayName { display_name } => {
            client.set_device_display_name(&display_name).await?;
            Ok(json!({"saved":true}))
        }
        Command::ObserveState { after } => Ok(state_snapshot_json(
            client.observe_state(after.parse()?).await?,
        )),
        Command::Address => Ok(json!({"address":client.address()})),
        Command::Invite { path, text } => {
            let invitation = client.invitation().await?;
            if text {
                save_private(&path, invitation.text()?.as_bytes())
            } else {
                save_invitation(&path, &invitation)
            }
        }
        Command::DeliverInvitation {
            pairing_path,
            invitation_path,
        } => {
            let pairing =
                crate::invitation_pairing::PairingInfo::decode(&std::fs::read(pairing_path)?)?;
            client
                .deliver_invitation(&pairing, &read_invitation(&invitation_path)?)
                .await?;
            Ok(json!({"invitation_saved":true}))
        }
        Command::PairingInformation { .. }
        | Command::PairingStatus
        | Command::FinishPairing { .. } => Err("not a pairing receiver".into()),
        Command::IssuePrecode {
            path,
            seconds,
            max_uses,
        } => {
            let expires = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs()
                .checked_add(seconds)
                .ok_or("invalid expiry")?;
            save_invitation(&path, &client.issue_precode(expires, max_uses).await?)
        }
        Command::RevokePrecode { path } => {
            client.revoke_precode(&read_invitation(&path)?).await?;
            Ok(json!({"revoked":true}))
        }
        Command::PrecodeStatus { path } => {
            Ok(json!({"uses":client.precode_uses(&read_invitation(&path)?).await?}))
        }
        Command::Request {
            path,
            authorization_only,
        } => {
            let result = if let Some(path) = path {
                let invitation = read_invitation(&path)?;
                if authorization_only {
                    client.receive_authorization(&invitation).await
                } else {
                    client.request_admission(&invitation).await
                }
            } else {
                client.continue_admission(authorization_only).await
            };
            if client.status().await.manual_rejected {
                return Ok(json!({"stage":"Rejected","automatic_retry":false}));
            }
            let stage = result?;
            Ok(json!({"stage":format!("{stage:?}")}))
        }
        Command::NewManualAttempt { path } => {
            if let Some(path) = path {
                client.new_manual_attempt(&read_invitation(&path)?).await?;
            } else {
                client.new_saved_manual_attempt().await?;
            }
            Ok(json!({"stage":"AwaitingApproval"}))
        }
        Command::NewRejoinAttempt { path } => {
            client.new_rejoin_attempt(&read_invitation(&path)?).await?;
            Ok(json!({"stage":"AwaitingApproval"}))
        }
        Command::Reject {
            applicant,
            request_id,
        } => {
            let request = AdmissionRequest {
                applicant: applicant.parse()?,
                request_id: hex::decode(request_id)?
                    .try_into()
                    .map_err(|_| "invalid request identifier")?,
            };
            client.reject(&request).await?;
            Ok(json!({"rejected":true}))
        }
        Command::Requests => Ok(
            json!({"requests":client.requests_with_display_names().await?.iter()
                .map(|(request, name)| admission_request_json(request, name.as_deref())).collect::<Vec<_>>()}),
        ),
        Command::AdmissionHistory => Ok(json!(
            client
                .admission_history_with_display_names()
                .await?
                .iter()
                .map(|(entry, name)| crate::device_name::with_display_name(
                    entry.public_json(),
                    name.as_deref()
                ))
                .collect::<Vec<_>>()
        )),
        Command::Approve {
            applicant,
            request_id,
        } => {
            let request = AdmissionRequest {
                applicant: applicant.parse()?,
                request_id: hex::decode(request_id)?
                    .try_into()
                    .map_err(|_| "invalid request identifier")?,
            };
            Ok(json!({"stage":format!("{:?}",client.approve(&request).await?)}))
        }
        Command::Ping { address } => client.ping(endpoint_address(address)?).await,
        Command::FilesEnable { directory } => {
            client.enable_files(directory).await?;
            Ok(json!({"enabled":client.files_enabled()}))
        }
        Command::FilesDisable => {
            client.disable_files().await?;
            Ok(json!({"enabled":false}))
        }
        Command::FilesStatus => Ok(
            json!({"enabled":client.files_enabled(),"tasks":client.file_tasks(),
            "chunk_bytes":crate::data_stream::CHUNK_BYTES,
            "active_limit":crate::file_transfer::ACTIVE_TASKS,
            "history_limit":crate::file_transfer::TASK_HISTORY}),
        ),
        Command::ServiceStatus => client.service_status().await,
        Command::ServiceRule {
            provider,
            service,
            previous,
            rule,
        } => Ok(
            json!({"revision":client.set_service_rule(verifying_key(provider)?, service, previous.map(digest), rule).await?,"saved_locally":true}),
        ),
        Command::ServiceSync { address } => client.sync_services(endpoint_address(address)?).await,
        Command::CheckMembershipRemoval { address } => {
            let stage = match client
                .check_membership_removal(endpoint_address(address)?)
                .await
            {
                Ok(true) => "Removed",
                Ok(false) => "NoNotice",
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut) =>
                {
                    "TemporarilyUnreachable"
                }
                Err(error) => return Err(error),
            };
            Ok(json!({"stage": stage}))
        }
        Command::GuestIssue {
            service,
            path,
            provider,
            seconds,
        } => {
            let expires = crate::service_policy::now()
                .checked_add(seconds)
                .ok_or("invalid guest deadline")?;
            let invitation = client
                .issue_service_guest(
                    endpoint_address(provider)?,
                    service.unwrap_or(crate::service_policy::Service::Files),
                    expires,
                )
                .await?;
            save_private(&path, invitation.text()?.as_bytes())
        }
        Command::GuestRedeem => client.redeem_guest().await,
        Command::GuestStatus => Ok(client.guest_status().await?.unwrap_or(Value::Null)),
        Command::GuestEnd => client.end_guest().await,
        Command::GuestRevoke { invitation } => Ok(
            json!({"revision":client.revoke_guest(digest(invitation)).await?,"saved_locally":true}),
        ),
        Command::FileApprove { task } => Ok(json!({"approved":client.approve_file(&task)?})),
        Command::FileReject { task } => Ok(json!({"rejected":client.reject_file(&task)?})),
        Command::FileSend { address, path } => {
            Ok(json!({"task":client.send_file(endpoint_address(address)?,path).await?}))
        }
        Command::FileContinue { task, path } => {
            match path {
                Some(path) => client.continue_file_from_path(&task, path).await?,
                None => client.continue_file(&task).await?,
            }
            Ok(json!({"task": task}))
        }
        #[cfg(feature = "nat-lab-test-hooks")]
        Command::FileCut { task } => {
            client.test_cut_file(&task)?;
            Ok(json!({"cut":true}))
        }
        #[cfg(feature = "nat-lab-test-hooks")]
        Command::FileCutAfter {
            name,
            after,
            permanent,
        } => {
            client.test_cut_file_after(name, after, permanent);
            Ok(json!({"armed":true}))
        }
        Command::FileShareSend { peer, paths } => {
            let selection = crate::native_client::OwnedFileSelection::open(paths).await?;
            Ok(json!({"group":client.submit_share(endpoint_id(peer)?, selection).await?}))
        }
        Command::FileSharesStatus => Ok(json!({"groups":client.file_shares()})),
        Command::FileShareCancel { group } => {
            Ok(json!({"cancel_requested":client.cancel_file_share(group)?}))
        }
        Command::FileAbandon { task } => {
            client.abandon_file(&task)?;
            Ok(json!({"removed":true}))
        }
        Command::FileClearPartial { task } => {
            client.clear_file_partial(&task).await?;
            Ok(json!({"removed":true}))
        }
        Command::FileCheckResult { task } => {
            client.check_file_result(&task).await?;
            Ok(json!({"task":task}))
        }
        Command::FileCancel { task } => Ok(json!({"cancel_requested":client.cancel_file(&task)?})),
        Command::FileDisconnect { task } => {
            client.disconnect_file(&task)?;
            Ok(json!({"disconnected":true}))
        }
        #[cfg(feature = "nat-lab-test-hooks")]
        Command::FileDropReply { name, reply } => {
            client.test_drop_file_reply(name, reply);
            Ok(json!({"armed":true}))
        }
        Command::Stop => Err("stop must be completed by the node owner".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_file_rejects_oversize_even_with_trailing_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("password");
        let mut bytes = vec![b'x'; MAX_PASSPHRASE_BYTES];
        bytes.extend_from_slice(b"\r\n");
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            read_password_file(path.to_str().unwrap()).unwrap().len(),
            MAX_PASSPHRASE_BYTES
        );
        bytes.push(b'\n');
        fs::write(&path, &bytes).unwrap();
        let error = read_password_file(path.to_str().unwrap()).unwrap_err();
        assert_eq!(error.to_string(), "password file is too large");

        bytes.fill(b'x');
        fs::write(&path, &bytes[..MAX_PASSPHRASE_BYTES + 1]).unwrap();
        let error = read_password_file(path.to_str().unwrap()).unwrap_err();
        assert_eq!(error.to_string(), "password file is too large");
    }

    #[test]
    fn password_file_rejects_directory() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_password_file(dir.path().to_str().unwrap()).unwrap_err();
        assert_eq!(error.to_string(), "password file must be a regular file");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn password_file_rejects_fifo_without_waiting_for_a_writer() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        use std::{sync::mpsc, thread, time::Duration};

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("password");
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(read_password_file(fifo.to_str().unwrap()));
        });
        let error = receive
            .recv_timeout(Duration::from_secs(2))
            .expect("password reader waited for a FIFO writer")
            .unwrap_err();
        assert_eq!(error.to_string(), "password file must be a regular file");
    }
}

//! A thin, local JSON-lines test shell over the public native node interface.
//! Invitation capabilities are written to private files, never diagnostic output.
use std::{error::Error, fs::OpenOptions, io::Write, net::Ipv4Addr, path::Path, sync::Arc};

use iroh::{EndpointAddr, endpoint::Connection};
use miopunch_native_probe::{
    admission_gate::{ADMISSION_REQUEST_ALPN, PRECODE_REQUEST_ALPN, ProtocolScope},
    control_protocol::{AuthenticatedControl, ControlOwner, OwnedControl},
    daily_management::{ManagementAction, ManagementError, ManagementSession},
    genesis_recovery::GenesisCredential,
    management_store::StoreError,
    manual_admission::{AdmissionRequest, ManualExchange, ManualInvitation},
    native_network::NativeNetwork,
    offline_replica::REPLICA_ALPN,
    precode::Precode,
    resources::ResourceEndpoint,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::Mutex,
};

const BUSINESS: &[u8] = b"miopunch/desktop-test/1";
type CommandError = Box<dyn Error + Send + Sync>;

#[derive(Debug)]
struct ReplacementVerificationRequired;

impl std::fmt::Display for ReplacementVerificationRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("replacement copy requires member verification")
    }
}

impl Error for ReplacementVerificationRequired {}

fn requires_replacement_qualification(command: &Command) -> bool {
    matches!(
        command,
        Command::Invite { .. }
            | Command::IssuePrecode { .. }
            | Command::RevokePrecode { .. }
            | Command::RefreshInvitation { .. }
            | Command::Approve { .. }
            | Command::OpenBusiness { .. }
            | Command::Business
            | Command::Ping { .. }
            | Command::Sync { .. }
            | Command::Manage { .. }
            | Command::ConfirmGenesisAction { .. }
    )
}

fn session_alpns(replacement_ready: bool) -> Vec<Vec<u8>> {
    if !replacement_ready {
        return Vec::new();
    }
    vec![
        ADMISSION_REQUEST_ALPN.to_vec(),
        PRECODE_REQUEST_ALPN.to_vec(),
        BUSINESS.to_vec(),
        REPLICA_ALPN.to_vec(),
    ]
}

#[derive(Serialize, Deserialize)]
struct InvitationFile {
    version: u32,
    invitation: String,
    address: EndpointAddr,
    #[serde(default)]
    precode: Option<String>,
}

impl InvitationFile {
    fn read(path: &str) -> Result<Self, CommandError> {
        let saved: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        let invitation = saved.material()?;
        if saved.version != 1
            || saved.address.id != invitation.contact
            || saved
                .code()?
                .is_some_and(|code| code.invitation() != invitation)
        {
            return Err("invalid invitation binding".into());
        }
        Ok(saved)
    }

    fn code(&self) -> Result<Option<Precode>, CommandError> {
        self.precode
            .as_ref()
            .map(|encoded| {
                Ok(Precode::decode(
                    &hex::decode(encoded)?
                        .try_into()
                        .map_err(|_| "invalid precode length")?,
                )?)
            })
            .transpose()
    }

    fn material(&self) -> Result<ManualInvitation, CommandError> {
        Ok(ManualInvitation::decode(
            &hex::decode(&self.invitation)?
                .try_into()
                .map_err(|_| "invalid invitation length")?,
        )?)
    }
}

pub async fn join(path: &str, invitation_path: &str) -> Result<NativeNetwork, Box<dyn Error>> {
    let invitation =
        InvitationFile::read(invitation_path).map_err(|_| "invalid invitation file")?;
    Ok(NativeNetwork::join(
        path,
        invitation.material().map_err(|_| "invalid invitation")?,
    )
    .await?)
}

#[derive(Deserialize)]
struct Request {
    id: u64,
    #[serde(flatten)]
    command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Invite {
        path: String,
    },
    IssuePrecode {
        path: String,
        seconds: u64,
        max_uses: Option<u64>,
    },
    PrecodeStatus {
        path: String,
    },
    RevokePrecode {
        path: String,
    },
    RefreshInvitation {
        path: String,
        destination: String,
    },
    Request {
        path: String,
        #[serde(default)]
        pause_before_save: bool,
    },
    Requests,
    Approve {
        applicant: String,
        request_id: String,
    },
    Status,
    Resources,
    Observe,
    SaveResources {
        config: miopunch_native_probe::resources::ResourceConfig,
    },
    Ping {
        address: EndpointAddr,
        #[serde(default)]
        hints_only: bool,
    },
    Sync {
        address: EndpointAddr,
        #[serde(default)]
        hints_only: bool,
    },
    Address,
    OpenBusiness {
        address: EndpointAddr,
        #[serde(default)]
        hints_only: bool,
    },
    Business,
    BusinessStatus,
    Manage {
        action: Action,
        target: p2panda_core::VerifyingKey,
    },
    ConfirmGenesisAction {
        path: String,
        seconds: u64,
        action: Action,
        target: p2panda_core::VerifyingKey,
    },
    CancelGenesisConfirmation,
    Stop,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    AddMember,
    RemoveMember,
    AppointAdministrator,
    DemoteAdministrator,
}

impl Action {
    fn for_target(self, target: p2panda_core::VerifyingKey) -> ManagementAction {
        match self {
            Self::AddMember => ManagementAction::AddMember(target),
            Self::RemoveMember => ManagementAction::RemoveMember(target),
            Self::AppointAdministrator => ManagementAction::AppointAdministrator(target),
            Self::DemoteAdministrator => ManagementAction::DemoteAdministrator(target),
        }
    }
}

fn error_code(error: &(dyn Error + Send + Sync + 'static)) -> &'static str {
    if error.is::<ReplacementVerificationRequired>() {
        return "replacement_verification_required";
    }
    if let Some(error) = error.downcast_ref::<ManagementError>() {
        return match error {
            ManagementError::ElevationRequired => "elevation_required",
            ManagementError::InvalidCredential => "invalid_genesis_credential",
            ManagementError::InvalidSession => "invalid_management_session",
            ManagementError::Store(StoreError::Auth(_)) => "permission_denied",
            ManagementError::Store(_) | ManagementError::Node(_) => {
                "storage_or_verification_failed"
            }
            ManagementError::InvalidWindow => "invalid_elevation_window",
        };
    }
    if error.is::<miopunch_native_probe::resources::ResourceContactError>() {
        return "temporarily_unreachable";
    }
    if let Some(error) =
        error.downcast_ref::<miopunch_native_probe::manual_admission::ManualAdmissionError>()
    {
        use miopunch_native_probe::manual_admission::ManualAdmissionError;
        return match error {
            ManualAdmissionError::Rejected => "admission_rejected",
            ManualAdmissionError::PathUnavailable => "delivery_incomplete",
            ManualAdmissionError::TimedOut => "admission_timeout",
            ManualAdmissionError::Store(StoreError::AdmissionPaused) => "admission_paused",
            _ => "storage_or_verification_failed",
        };
    }
    "invalid_request_or_operation_failed"
}

fn status(node: &NativeNetwork) -> Value {
    let status = node.status();
    json!({"node": status.node_id.to_string(), "network": status.anchor.root.to_string(),
        "genesis": status.anchor.genesis.to_string(), "stage": format!("{:?}", node.admission_stage()),
        "records": status.applied_count, "members": status.members.iter().map(|(id, access)|
            json!({"node": id.to_string(), "role": if *access == p2panda_auth::Access::manage() {"admin"} else {"member"}})
        ).collect::<Vec<_>>()})
}

fn write_private(path: &str, value: &impl Serialize) -> Result<(), CommandError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(Path::new(path))?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    Ok(())
}

fn emit(value: Value) {
    println!("{value}");
    let _ = std::io::stdout().flush();
}

fn paths(connection: &Connection) -> Value {
    json!({"connection": connection.stable_id(), "peer": connection.remote_id().to_string(),
        "paths": connection.paths().iter().map(|path| json!({"remote": path.remote_addr(),
            "local": format!("{:?}", path.local_addr()), "selected": path.is_selected(),
            "tx_bytes": path.stats().udp_tx.bytes, "rx_bytes": path.stats().udp_rx.bytes,
            "stream_tx": path.stats().frame_tx.stream, "stream_rx": path.stats().frame_rx.stream})).collect::<Vec<_>>()})
}

async fn dispatch(
    command: Command,
    node: &mut NativeNetwork,
    resources: &ResourceEndpoint,
    session: &mut ManagementSession,
    held: &mut Option<Connection>,
) -> Result<Value, CommandError> {
    if !node.replacement_ready() && requires_replacement_qualification(&command) {
        return Err(Box::new(ReplacementVerificationRequired));
    }
    match command {
        Command::Invite { path } => {
            write_private(
                &path,
                &InvitationFile {
                    version: 1,
                    invitation: hex::encode(node.manual_invitation()?.encode()),
                    address: resources.addr(),
                    precode: None,
                },
            )?;
            Ok(json!({"saved": true}))
        }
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
            let code = node.issue_precode(expires, max_uses).await?;
            write_private(
                &path,
                &InvitationFile {
                    version: 1,
                    invitation: hex::encode(code.invitation().encode()),
                    address: resources.addr(),
                    precode: Some(hex::encode(code.encode())),
                },
            )?;
            Ok(json!({"saved": true}))
        }
        Command::PrecodeStatus { path } => {
            let code = InvitationFile::read(&path)?
                .code()?
                .ok_or("not a precode")?;
            let result = node.precode_usage_status(&code).await?;
            Ok(json!({"uses": result.saved_uses, "count_trusted": result.count_trusted}))
        }
        Command::RevokePrecode { path } => {
            let code = InvitationFile::read(&path)?
                .code()?
                .ok_or("not a precode")?;
            node.revoke_precode(&code).await?;
            Ok(json!({"revoked": true}))
        }
        Command::RefreshInvitation { path, destination } => {
            let mut invitation = InvitationFile::read(&path)?;
            if invitation.material()? != node.manual_invitation()? {
                return Err("wrong invitation contact".into());
            }
            invitation.address = resources.addr();
            write_private(&destination, &invitation)?;
            Ok(json!({"saved": true}))
        }
        Command::Request {
            path,
            pause_before_save,
        } => {
            let invitation = InvitationFile::read(&path)?;
            let code = invitation.code()?;
            if let Some(code) = &code {
                node.begin_precode_completion(code).await?;
            }
            let alpn = if code.is_some() {
                PRECODE_REQUEST_ALPN
            } else {
                ADMISSION_REQUEST_ALPN
            };
            let connection = resources.connect_control(invitation.address, alpn).await?;
            let result = async {
                let exchange = if let Some(code) = &code {
                    node.request_precode_admission(&connection, code).await?
                } else {
                    node.request_manual_admission(&connection).await?
                };
                match exchange {
                    ManualExchange::AwaitingApproval => {}
                    ManualExchange::Materials(materials) => {
                        if !pause_before_save {
                            node.complete_manual_admission(materials).await?;
                        }
                    }
                }
                Ok::<_, CommandError>(json!({"stage": format!("{:?}", node.admission_stage())}))
            }
            .await;
            connection.close(0u32.into(), b"desktop request ended");
            result
        }
        Command::Requests => Ok(
            json!({"requests": node.manual_requests().await?.iter().map(|request|
            json!({"applicant": request.applicant.to_string(), "request_id": hex::encode(request.request_id)})
        ).collect::<Vec<_>>()}),
        ),
        Command::Approve {
            applicant,
            request_id,
        } => {
            let request = AdmissionRequest {
                applicant: applicant.parse()?,
                request_id: hex::decode(request_id)?
                    .try_into()
                    .map_err(|_| "invalid request id")?,
            };
            let approved = node.approve_manual_admission(&request).await?;
            Ok(json!({"stage": format!("{:?}", approved.stage)}))
        }
        Command::Status => Ok(status(node)),
        Command::Resources => Ok(json!({"config": node.resource_configuration()?})),
        Command::Observe => {
            let mut results = Vec::new();
            for origin in node.resource_configuration()?.udp_stun_resources() {
                let started = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis();
                match resources.endpoint().observe_udp_stun(&origin).await {
                    Ok(observation) => results.push(json!({"service": origin, "protocol": "STUN/UDP/RFC8489",
                        "started_unix_ms": started, "destination": observation.destination,
                        "local_socket": observation.local_addr, "mapped": observation.mapped,
                        "transaction_and_source_validated": true, "fresh": observation.is_fresh(),
                        "valid_for_ms": observation.valid_until.saturating_duration_since(std::time::Instant::now()).as_millis()})),
                    Err(error) => results.push(json!({"service": origin, "protocol": "STUN/UDP/RFC8489",
                        "started_unix_ms": started, "fresh": false, "error": error.to_string()})),
                }
            }
            for origin in node.resource_configuration()?.tcp_stun_resources() {
                let started = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis();
                match resources.observe_tcp_stun(&origin).await {
                    Ok(observation) => results.push(json!({"service": origin, "protocol": "STUN/TCP/RFC8489",
                        "started_unix_ms": started, "destination": observation.destination,
                        "transport_listener": observation.listener, "local_socket": observation.local_addr, "mapped": observation.mapped,
                        "transaction_and_source_validated": true, "retained_connection": true, "fresh": observation.is_fresh(),
                        "valid_for_ms": observation.valid_until.saturating_duration_since(std::time::Instant::now()).as_millis()})),
                    Err(error) => results.push(json!({"service": origin, "protocol": "STUN/TCP/RFC8489",
                        "started_unix_ms": started, "fresh": false, "error": error.to_string()})),
                }
            }
            Ok(
                json!({"bound_sockets": resources.endpoint().bound_sockets(), "observations": results}),
            )
        }
        Command::SaveResources { config } => {
            node.save_resource_configuration(&config)?;
            Ok(json!({"effective_on_restart": true}))
        }
        Command::Address => Ok(
            json!({"address": resources.addr(), "custom": resources.endpoint().custom_addrs(), "mqtt": resources.mqtt_diagnostics()}),
        ),
        Command::OpenBusiness {
            address,
            hints_only,
        } => {
            if let Some(previous) = held.take() {
                previous.close(0u32.into(), b"replaced test connection");
            }
            let connection = if hints_only {
                tokio::time::timeout(
                    std::time::Duration::from_secs(25),
                    resources.endpoint().connect(address, BUSINESS),
                )
                .await??
            } else {
                resources.connect(address, BUSINESS).await?
            };
            let result = paths(&connection);
            *held = Some(connection);
            Ok(result)
        }
        Command::Business => {
            let connection = held.as_ref().ok_or("no held business connection")?;
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                let (mut send, mut recv) = connection.open_bi().await?;
                send.write_all(b"PING").await?;
                send.finish()?;
                if recv.read_to_end(64).await? != b"PONG" {
                    return Err("unexpected reply".into());
                }
                Ok::<_, CommandError>(json!({"reply": "PONG", "transport": paths(connection)}))
            })
            .await?
        }
        Command::BusinessStatus => Ok(json!({"transport": held.as_ref().map(paths),
            "close_reason": held.as_ref().and_then(|connection| connection.close_reason()).map(|reason| reason.to_string())})),
        Command::Ping {
            address,
            hints_only,
        } => {
            // Advanced Endpoint hints are useful for measuring a single carrier's
            // bootstrap. The configured Endpoint still enforces all resource and
            // admission rules; ordinary calls retain ResourceEndpoint recovery.
            let connection = if hints_only {
                tokio::time::timeout(
                    std::time::Duration::from_secs(25),
                    resources.endpoint().connect(address, BUSINESS),
                )
                .await??
            } else {
                resources.connect(address, BUSINESS).await?
            };
            let result = async {
                let (mut send, mut recv) = connection.open_bi().await?;
                send.write_all(b"PING").await?;
                send.finish()?;
                if recv.read_to_end(64).await? != b"PONG" {
                    return Err("unexpected reply".into());
                }
                Ok::<_, CommandError>(json!({"reply": "PONG", "transport": paths(&connection)}))
            }
            .await;
            connection.close(0u32.into(), b"desktop ping ended");
            result
        }
        Command::Sync {
            address,
            hints_only,
        } => {
            let connection = if hints_only {
                tokio::time::timeout(
                    std::time::Duration::from_secs(25),
                    resources.endpoint().connect(address, REPLICA_ALPN),
                )
                .await??
            } else {
                resources.connect(address, REPLICA_ALPN).await?
            };
            let result = node.sync_replica(&connection).await;
            let transport = paths(&connection);
            connection.close(0u32.into(), b"desktop sync ended");
            let result = result?;
            Ok(
                json!({"complete": result.complete(), "source": result.source.to_string(), "transport": transport}),
            )
        }
        Command::Manage { action, target } => {
            let result = node.manage(session, action.for_target(target)).await?;
            Ok(json!({"record": result.record.to_string()}))
        }
        Command::ConfirmGenesisAction {
            path,
            seconds,
            action,
            target,
        } => {
            let bytes = zeroize::Zeroizing::new(std::fs::read(path)?);
            let bytes: &[u8; 64] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| "invalid credential file")?;
            let credential = GenesisCredential::from_saved(
                bytes[..32].try_into().unwrap(),
                p2panda_core::Hash::from_bytes(bytes[32..].try_into().unwrap()),
            );
            node.confirm_genesis_action(
                session,
                credential,
                action.for_target(target),
                std::time::Duration::from_secs(seconds),
            )?;
            Ok(json!({"confirmed": true, "seconds": seconds}))
        }
        Command::CancelGenesisConfirmation => {
            session.exit_genesis_elevation();
            Ok(json!({"confirmed": false}))
        }
        Command::Stop => Ok(json!({"stopped": true})),
    }
}

async fn serve(
    connection: Connection,
    node: Arc<Mutex<NativeNetwork>>,
) -> Result<(), CommandError> {
    let result = async {
        if !node.lock().await.replacement_ready() {
            return Err(Box::new(ReplacementVerificationRequired) as CommandError);
        }
        if connection.alpn() == REPLICA_ALPN {
            node.lock().await.serve_replica(&connection).await?;
        } else if connection.alpn() == BUSINESS {
            loop {
                let (send, recv) = tokio::select! {
                    streams = connection.accept_bi() => streams?,
                    _ = connection.closed() => break,
                };
                miopunch_native_probe::member_message::serve(send, recv).await?;
            }
        }
        connection.closed().await;
        Ok::<_, CommandError>(())
    }
    .await;
    if result.is_err() {
        connection.close(0u32.into(), b"desktop request failed");
    }
    result
}

async fn serve_control(
    connection: ControlOwner,
    node: Arc<Mutex<NativeNetwork>>,
) -> Result<(), CommandError> {
    let result = async {
        let stage = {
            let mut node = node.lock().await;
            if !node.replacement_ready() {
                return Err(Box::new(ReplacementVerificationRequired) as CommandError);
            }
            match connection.alpn() {
                PRECODE_REQUEST_ALPN => node.serve_precode_admission(&connection).await?,
                ADMISSION_REQUEST_ALPN => node.serve_manual_admission(&connection).await?,
                _ => return Err("unsupported control protocol".into()),
            }
        };
        emit(json!({"event":"admission","stage":format!("{stage:?}")}));
        connection.revocation_handle().closed().await;
        Ok::<_, CommandError>(())
    }
    .await;
    if result.is_err() {
        connection.close(0u32.into(), b"desktop control request failed");
    }
    result
}

pub async fn session(path: &str, bind_ip: Ipv4Addr) -> Result<(), Box<dyn Error>> {
    let node = NativeNetwork::open(path).await?;
    let replacement_ready = node.replacement_ready();
    if replacement_ready {
        node.admission_gate()
            .register_protocol(BUSINESS, ProtocolScope::Member);
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let mut session = node.begin_management_session();
    let resources = if let Ok(proxy) = std::env::var("MIOPUNCH_RELAY_PROXY") {
        node.bind_configured_endpoint_with(
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .bind_addr((bind_ip, 0))?
                .proxy_url(proxy.parse()?),
        )
        .await?
    } else {
        node.bind_configured_endpoint(bind_ip).await?
    };
    resources
        .endpoint()
        .set_alpns(session_alpns(replacement_ready));
    emit(
        json!({"event": "ready", "node": node.status().node_id.to_string(), "address": resources.addr()}),
    );
    let node = Arc::new(Mutex::new(node));
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut handlers = tokio::task::JoinSet::new();
    let mut held = None;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let request = match serde_json::from_str::<Request>(&line) {
                    Ok(request) => request,
                    Err(_) => { emit(json!({"id": null, "ok": false, "error": "invalid_command"})); continue; }
                };
                let stop = matches!(request.command, Command::Stop);
                let result = dispatch(request.command, &mut *node.lock().await, &resources, &mut session, &mut held).await;
                match result {
                    Ok(result) => emit(json!({"id": request.id, "ok": true, "result": result})),
                    Err(error) => emit(json!({"id": request.id, "ok": false, "error": error_code(error.as_ref())})),
                }
                if stop { break }
            },
            incoming = resources.endpoint().accept() => {
                let Some(incoming) = incoming else { break };
                let node = node.clone();
                handlers.spawn(async move {
                    if !node.lock().await.replacement_ready() {
                        incoming.refuse();
                        return Err(Box::new(ReplacementVerificationRequired) as CommandError);
                    }
                    let mut accepting=incoming.accept()?;
                    let alpn=accepting.alpn().await?;
                    if matches!(alpn.as_slice(),ADMISSION_REQUEST_ALPN|PRECODE_REQUEST_ALPN) {
                        let control=Arc::new(accepting.into_control().await?);
                        serve_control(control.retain_control(),node).await
                    } else {serve(accepting.await?,node).await}
                });
            },
            Some(result) = handlers.join_next(), if !handlers.is_empty() => {
                match result {
                    Ok(Err(error)) => emit(json!({"event": "incoming_failed", "error": error_code(error.as_ref())})),
                    Err(_) => emit(json!({"event": "incoming_failed", "error": "handler_failed"})),
                    Ok(Ok(())) => {},
                }
            },
        }
    }
    session.end();
    if let Some(connection) = held.take() {
        connection.close(0u32.into(), b"test shell stopped");
    }
    resources.close().await;
    handlers.abort_all();
    while handlers.join_next().await.is_some() {}
    Arc::try_unwrap(node)
        .map_err(|_| "node still owned")?
        .into_inner()
        .close()
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unqualified_replacement_session_omits_member_alpns_and_rejects_member_commands() {
        let unqualified_alpns = session_alpns(false);
        assert!(unqualified_alpns.is_empty());
        assert!(!unqualified_alpns.iter().any(|alpn| alpn.as_slice() == ADMISSION_REQUEST_ALPN));
        assert!(!unqualified_alpns.iter().any(|alpn| alpn.as_slice() == PRECODE_REQUEST_ALPN));
        assert!(!unqualified_alpns.iter().any(|alpn| alpn.as_slice() == BUSINESS));
        assert!(!unqualified_alpns.iter().any(|alpn| alpn.as_slice() == REPLICA_ALPN));

        let qualified_alpns = session_alpns(true);
        assert!(qualified_alpns.iter().any(|alpn| alpn.as_slice() == ADMISSION_REQUEST_ALPN));
        assert!(qualified_alpns.iter().any(|alpn| alpn.as_slice() == PRECODE_REQUEST_ALPN));
        assert!(qualified_alpns.iter().any(|alpn| alpn.as_slice() == BUSINESS));
        assert!(qualified_alpns.iter().any(|alpn| alpn.as_slice() == REPLICA_ALPN));

        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        let backup = dir.path().join("backup");
        let restored_path = dir.path().join("restored");
        let admin = NativeNetwork::create(&origin).await.unwrap();
        let mut offline_config = miopunch_native_probe::resources::ResourceConfig::default();
        offline_config.replacement = Some(vec![]);
        offline_config.lan_discovery = miopunch_native_probe::resources::LanDiscovery::Disabled;
        offline_config.disabled_uses = std::collections::BTreeSet::from([
            miopunch_native_probe::resources::ResourceUse::Observation,
            miopunch_native_probe::resources::ResourceUse::Lookup,
            miopunch_native_probe::resources::ResourceUse::Signaling,
            miopunch_native_probe::resources::ResourceUse::DataRelay,
        ]);
        admin.save_resource_configuration(&offline_config).unwrap();
        let invitation = admin.manual_invitation().unwrap();
        admin.create_backup(&backup).await.unwrap();

        let mut restored = NativeNetwork::restore_backup(&backup, &restored_path)
            .await
            .unwrap();
        assert!(!restored.replacement_ready());
        let mut session = restored.begin_management_session();
        let resources = restored
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let mut held = None;
        let peer_key = p2panda_core::SigningKey::generate().verifying_key();
        let peer_addr = EndpointAddr::new(iroh::SecretKey::generate().public());
        let invite_path = dir.path().join("invite.json");
        let precode_path = dir.path().join("precode.json");
        let refresh_dest = dir.path().join("refreshed.json");

        for command in [
            Command::Invite {
                path: invite_path.to_string_lossy().into_owned(),
            },
            Command::IssuePrecode {
                path: precode_path.to_string_lossy().into_owned(),
                seconds: 300,
                max_uses: Some(1),
            },
            Command::RevokePrecode {
                path: precode_path.to_string_lossy().into_owned(),
            },
            Command::RefreshInvitation {
                path: invite_path.to_string_lossy().into_owned(),
                destination: refresh_dest.to_string_lossy().into_owned(),
            },
            Command::Approve {
                applicant: peer_key.to_string(),
                request_id: hex::encode([7u8; 16]),
            },
            Command::ConfirmGenesisAction {
                path: origin.join("genesis.credential").to_string_lossy().into_owned(),
                seconds: 60,
                action: Action::RemoveMember,
                target: peer_key,
            },
            Command::OpenBusiness {
                address: peer_addr.clone(),
                hints_only: true,
            },
            Command::Business,
            Command::Ping {
                address: peer_addr.clone(),
                hints_only: true,
            },
            Command::Sync {
                address: peer_addr,
                hints_only: true,
            },
            Command::Manage {
                action: Action::AddMember,
                target: peer_key,
            },
        ] {
            let err = dispatch(command, &mut restored, &resources, &mut session, &mut held)
                .await
                .unwrap_err();
            assert_eq!(
                error_code(err.as_ref()),
                "replacement_verification_required"
            );
        }

        assert!(!invite_path.exists());
        assert!(!precode_path.exists());
        assert!(!refresh_dest.exists());

        assert!(
            dispatch(
                Command::Status,
                &mut restored,
                &resources,
                &mut session,
                &mut held,
            )
            .await
            .is_ok()
        );
        assert!(
            dispatch(
                Command::Requests,
                &mut restored,
                &resources,
                &mut session,
                &mut held,
            )
            .await
            .is_ok()
        );

        session.end();

        // Defense-in-depth: even if an inbound control connection reaches `serve_control`,
        // an unqualified replacement copy must reject both admission and precode protocols.
        let applicant = NativeNetwork::join(dir.path().join("applicant"), invitation)
            .await
            .unwrap();
        applicant
            .save_resource_configuration(&offline_config)
            .unwrap();
        let applicant_resources = applicant
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        resources.endpoint().set_alpns(vec![
            ADMISSION_REQUEST_ALPN.to_vec(),
            PRECODE_REQUEST_ALPN.to_vec(),
        ]);
        let restored = Arc::new(Mutex::new(restored));
        for alpn in [ADMISSION_REQUEST_ALPN, PRECODE_REQUEST_ALPN] {
            let (client_conn, server_conn) = tokio::join!(
                applicant_resources.connect_control(resources.addr(), alpn),
                async {
                    let incoming = resources.endpoint().accept().await.unwrap();
                    let mut accepting = incoming.accept().unwrap();
                    let accepted_alpn = accepting.alpn().await.unwrap();
                    assert_eq!(accepted_alpn.as_slice(), alpn);
                    Arc::new(accepting.into_control().await.unwrap())
                }
            );
            let client_conn = client_conn.unwrap();
            let err = serve_control(server_conn.retain_control(), restored.clone())
                .await
                .unwrap_err();
            assert_eq!(
                error_code(err.as_ref()),
                "replacement_verification_required"
            );
            client_conn.close(0u32.into(), b"test done");
        }

        applicant_resources.close().await;
        applicant.close().await;
        resources.close().await;
        Arc::try_unwrap(restored)
            .map_err(|_| "restored still owned")
            .unwrap()
            .into_inner()
            .close()
            .await;
    }
}

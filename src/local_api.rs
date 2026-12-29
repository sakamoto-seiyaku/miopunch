//! Transport-independent native LocalAPI. A listener authenticates each control
//! record after it arrives. No request supplies an identity or access tier.

use std::{
    collections::VecDeque,
    fs,
    future::Future,
    io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use miocube_types::{DigestId, NetworkId, NodeId, VerifyingKeyId, host_ipc::*};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::RwLock,
    task::JoinSet,
};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};
use zeroize::Zeroizing;

#[cfg(test)]
use crate::manual_admission::AdmissionStage;
use crate::{
    local_frame::{
        self, ConnectionLeaseGuard, FrameFault as IpcError, FrameKind, FrameLimit, FrameReader,
        MAX_FRAME_BYTES, WRITE_TIMEOUT, is_clean_eof, write_json_frame_with_timeout,
    },
    native_client::{ClientError, ClientStatus, MembershipStage, NativeClient, ViewScope},
    native_pairing::{NativePairing, PairingProfile, PairingReceipt},
    resources::ContactClass,
};

mod commands;
pub(crate) use commands::call_virtual_network;
pub use commands::leave_network;
mod secrets;
pub use secrets::{read_recovery_card_file, verify_recovery_card};
mod streams;
pub use streams::archive;

/// Incremental LocalAPI file verification over borrowed frame bodies. The
/// CLI and server each hash their own bytes, never a peer-provided digest.
#[derive(Default)]
pub struct LocalApiFileDigest(sha2::Sha256);

impl LocalApiFileDigest {
    pub fn update(&mut self, bytes: &[u8]) {
        use sha2::Digest;
        self.0.update(bytes);
    }

    pub fn finish(self) -> String {
        use sha2::Digest;
        hex::encode(self.0.finalize())
    }
}

#[cfg(windows)]
pub(crate) use streams::sweep_file_staging;
#[cfg(test)]
pub(crate) mod tests;

// Only the native crate knows whether the workspace enabled its test drivers.
// CLI-only builds must not require those drivers in the production dependency.
#[cfg(feature = "miocube-test-hooks")]
#[doc(hidden)]
#[macro_export]
macro_rules! with_native_test_hooks {
    ($test:item) => {
        $test
    };
}

#[cfg(not(feature = "miocube-test-hooks"))]
#[doc(hidden)]
#[macro_export]
macro_rules! with_native_test_hooks {
    ($test:item) => {};
}

/// Native operations shared by the standalone UI and the Session 0 adapter.
pub mod host_features {
    pub(crate) use super::commands::list_host_guests;
    pub use super::commands::{
        abandon_file, confirmation_routes, list_precodes, read_host_features, run_host_netcheck,
    };
    use super::commands::{
        add_host_serve_rule, create_host_guest, create_host_precode, query_remote_acl,
        remove_host_serve_rule, revoke_host_guest, revoke_host_precode, set_host_remote_policy,
        set_host_serve_rule_enabled, set_host_service_enabled, set_host_service_peer_rule,
        start_host_forward, stop_host_forward,
    };
    pub use super::secrets::{export_host_backup, prepare_host_backup, save_host_backup};

    use super::*;
    use miocube_types::host_ipc::{
        UserControlRequest as UserRequest, UserControlResponse as UserResponse,
    };

    /// Shared native operations once the owning host has selected a live node.
    /// Host-sensitive services and lifecycle requests are handled by the adapters.
    pub async fn call(
        client: Arc<NativeClient>,
        node_dir: &Path,
        request: UserRequest,
    ) -> ApiResult<UserResponse> {
        match request {
            UserRequest::SetLocalServiceEnabled { service, enabled } => {
                set_host_service_enabled(&client, service, enabled, node_dir).await?;
            }
            UserRequest::SetLocalServicePeerRule {
                service,
                peer,
                allowed,
            } => {
                set_host_service_peer_rule(&client, service, peer, allowed).await?;
            }
            UserRequest::QueryRemoteProviderPolicies => {
                return Ok(UserResponse::RemoteAcl {
                    snapshot: query_remote_acl(&client).await?,
                });
            }
            UserRequest::SetRemoteProviderPolicy {
                provider,
                scope,
                target,
                allowed,
                expected_revision,
            } => {
                set_host_remote_policy(
                    &client,
                    &provider,
                    &scope,
                    target,
                    allowed,
                    expected_revision,
                )
                .await?;
            }
            UserRequest::AddServeRule {
                target,
                label,
                allowed_peers,
            } => {
                add_host_serve_rule(&client, &target, label.as_deref(), &allowed_peers).await?;
            }
            UserRequest::SetServeRuleEnabled { id, enabled } => {
                set_host_serve_rule_enabled(&client, &id, enabled).await?;
            }
            UserRequest::RemoveServeRule { id } => {
                remove_host_serve_rule(&client, &id).await?;
            }
            UserRequest::StartForward {
                peer,
                bind_addr,
                target,
                protocol,
            } => {
                let entry = start_host_forward(client, peer, &bind_addr, &target, protocol).await?;
                return Ok(UserResponse::ForwardStarted { entry });
            }
            UserRequest::StopForward { id } => {
                stop_host_forward(&client, &id).await?;
            }
            UserRequest::CreatePrecode {
                note,
                ttl_secs,
                max_uses,
            } => {
                return create_host_precode(&client, note, ttl_secs, max_uses).await;
            }
            UserRequest::RevokePrecode { id } => revoke_host_precode(&client, id).await?,
            UserRequest::CreateGuestInvitation {
                alias,
                services,
                ttl_secs,
            } => {
                return create_host_guest(&client, alias, services, ttl_secs).await;
            }
            UserRequest::ListGuests => {
                return Ok(UserResponse::Guests {
                    guests: list_host_guests(&client).await?,
                });
            }
            UserRequest::RevokeGuest { id } => revoke_host_guest(&client, id).await?,
            UserRequest::CreateTerminalWorkspace { peer, workspace } => {
                let endpoint_id = peer
                    .trim()
                    .parse::<iroh::EndpointId>()
                    .map_err(|_| invalid("invalid peer endpoint id"))?;
                let workspace = client
                    .create_terminal_workspace(iroh::EndpointAddr::new(endpoint_id), workspace)
                    .await
                    .map_err(failed("could not create terminal workspace"))?;
                return Ok(UserResponse::TerminalWorkspaceCreated { workspace });
            }
            UserRequest::TerminalEnvironments => {
                let environments = client
                    .terminal_environments_dto()
                    .await
                    .map_err(failed("could not probe terminal environments"))?;
                return Ok(UserResponse::TerminalEnvironments { environments });
            }
            UserRequest::ConfigureTerminalProvider {
                directory,
                distribution,
                enabled,
            } => {
                let config = client
                    .configure_terminal_provider(directory, distribution, enabled)
                    .await
                    .map_err(super::commands::provider_config_failure(
                        "could not configure terminal provider",
                    ))?;
                return Ok(UserResponse::TerminalProviderConfigured { config });
            }
            UserRequest::ConfigureWebOrigins {
                origins,
                trust_roots_pem,
            } => {
                let (enabled, origins) = client
                    .configure_web_origins(origins, trust_roots_pem)
                    .await
                    .map_err(super::commands::provider_config_failure(
                        "could not configure web origins",
                    ))?;
                return Ok(UserResponse::WebOriginsConfigured { enabled, origins });
            }
            UserRequest::OpenWebProxy { peer, url } => {
                let endpoint_id = peer
                    .trim()
                    .parse::<iroh::EndpointId>()
                    .map_err(|_| invalid("invalid peer endpoint id"))?;
                let session = client
                    .open_web_proxy(iroh::EndpointAddr::new(endpoint_id), &url)
                    .await
                    .map_err(super::commands::open_web_proxy_failure)?;
                return Ok(UserResponse::WebProxyOpened { session });
            }
            UserRequest::CloseWebProxy { id } => {
                let closed = client.close_web_proxy(&id).await;
                return Ok(UserResponse::WebProxyClosed { closed });
            }
            _ => {
                return Err(error(
                    Code::Unsupported,
                    "operation requires a host adapter",
                ));
            }
        }
        Ok(UserResponse::Ok)
    }
}

use LocalApiAccessTier::{Admin, Operator, ReadOnly};
use LocalApiErrorCode as Code;
use LocalApiRequest as Request;
use LocalApiResponse as Response;
use LocalApiStage as Stage;

const BIND: Ipv4Addr = Ipv4Addr::UNSPECIFIED;
const OPERATOR_SETTINGS: &str = "localapi-operator.json";
const MEMBER_SYNC_CONCURRENCY: usize = 4;
const MEMBER_SYNC_PEER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct LocalApiConnectionContext {
    pub tier: LocalApiAccessTier,
    pub caller_id: String,
    pub transport_label: String,
}

pub type LocalApiHostFuture<'a> = Pin<Box<dyn Future<Output = LocalApiResponse> + Send + 'a>>;

/// A handle to one runtime generation. The host cancels it
/// before retirement so streams and background work stop using that client.
#[derive(Clone)]
pub struct LocalApiLiveClient {
    /// Allocated once on installation, shared with the host's UI snapshot.
    pub run_id: NodeRunId,
    pub client: Arc<NativeClient>,
    pub cancel: CancellationToken,
}

pub enum LocalApiHostNode {
    Inactive(LocalApiStage),
    Running(LocalApiLiveClient),
}

pub enum LocalApiFileOperation<'a> {
    List,
    Approve(&'a str),
    Reject(&'a str),
    Cancel(&'a str),
    Resume(&'a str),
    Abandon(&'a str),
    // Available to the host's companion transport; LocalAPI has no cleanup opcode.
    CleanupPartial(&'a str),
}

/// Host-owned operations, called only after LocalAPI authorization. A hosted
/// server never opens or retires a client on its own.
pub trait LocalApiHostHooks: Send + Sync {
    fn node(&self) -> LocalApiHostNode;
    fn lifecycle(self: Arc<Self>, request: &LocalApiRequest) -> LocalApiHostFuture<'_>;
    fn set_service(
        &self,
        service: crate::service_policy::Service,
        enabled: bool,
    ) -> LocalApiHostFuture<'_>;
    fn files<'a>(&'a self, operation: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a>;

    /// Stream a verified companion receipt into LocalAPI's bounded, write-only
    /// destination. Drop the writer on completion. Only absence of this hook
    /// permits the older path-based adapter, never a failed transfer.
    fn stage_cli_receive_into<'a>(
        &'a self,
        _task_id: &'a str,
        _receipt: &'a miocube_types::files::FileReceipt,
        _dest: Box<dyn AsyncWrite + Unpin + Send>,
        _cancel: CancellationToken,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), LocalApiError>> + Send + 'a>>> {
        None
    }

    /// Stage only the requested receipt to the existing `dest` in private host storage.
    /// The hook owns the companion exchange, including cancellation of its writes.
    fn stage_cli_receive_file<'a>(
        &'a self,
        _task_id: &'a str,
        _receipt: &'a miocube_types::files::FileReceipt,
        _dest: &'a Path,
        _cancel: CancellationToken,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), LocalApiError>> + Send + 'a>>> {
        None
    }
}

#[cfg(unix)]
pub(crate) trait OperatorTransportPolicy: Send + Sync {
    fn publicly_traversable(&self) -> bool;
    fn validate_operator(&self, operator: Option<u32>) -> Result<(), String>;
    fn update_permissions(&self, operator: Option<u32>) -> Result<(), String>;
}

/// Shared state for all connections to a single native host.
#[derive(Clone)]
pub struct LocalApiServer {
    spool_budget: &'static crate::spool_file::SpoolBudget,
    data_dir: PathBuf,
    store: Arc<dyn NodeStore>,
    identity: Option<Arc<dyn OperatorIdentity>>,
    host_mode: LocalApiHostMode,
    host_hooks: Option<Arc<dyn LocalApiHostHooks>>,
    #[cfg(unix)]
    operator_transport: Option<Arc<dyn OperatorTransportPolicy>>,
    leases: local_frame::LeaseRegistry,
    state: Arc<RwLock<State>>,
    transition: Arc<Exclusive>,
    archive: Arc<Exclusive>,
    serve_update: Arc<Exclusive>,
    log: Arc<Mutex<VecDeque<String>>>,
    lifecycle: Arc<Lifecycle>,
}

struct State {
    node: Node,
    start_saved_work: bool,
    operator: Option<String>,
    operator_is_configured: bool,
    operator_epoch: CancellationToken,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Node::Running(active) = &self.node {
            active.cancel.cancel();
        }
    }
}

#[derive(Default)]
struct Lifecycle {
    registration: Mutex<()>,
    stop: CancellationToken,
    tasks: TaskTracker,
    retirement: tokio::sync::Mutex<()>,
}

impl Lifecycle {
    fn register(&self) -> ApiResult<std::sync::MutexGuard<'_, ()>> {
        let registration = self.registration.lock().unwrap();
        if self.stop.is_cancelled() {
            return Err(error(Code::Cancelled, "the daemon is shutting down"));
        }
        Ok(registration)
    }

    fn reserve_cleanup(&self) -> ApiResult<TaskTrackerToken> {
        let _registration = self.register()?;
        Ok(self.tasks.token())
    }

    fn spawn<F>(&self, work: F) -> ApiResult<tokio::task::JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let _registration = self.register()?;
        Ok(self.tasks.spawn(work))
    }

    fn close(&self) {
        let _registration = self.registration.lock().unwrap();
        self.stop.cancel();
        self.tasks.close();
    }
}

enum Node {
    Unconfigured,
    Starting,
    Pairing(NativePairing),
    Running(Active),
    Down(Option<Identity>),
}

impl Node {
    fn take_pairing(&mut self, receipt: Option<&PairingReceipt>) -> Option<NativePairing> {
        let Self::Pairing(pairing) = self else {
            return None;
        };
        if receipt.is_some_and(|receipt| !receipt.matches(pairing)) {
            return None;
        }
        let Self::Pairing(pairing) = std::mem::replace(self, Self::Starting) else {
            unreachable!()
        };
        Some(pairing)
    }
}

use LocalApiLiveClient as Active;

#[derive(Clone)]
struct Identity {
    node_id: NodeId,
    network_id: NetworkId,
    display_name: Option<String>,
    has_device_alias: bool,
}

impl From<&ClientStatus> for Identity {
    fn from(status: &ClientStatus) -> Self {
        Self {
            node_id: NodeId::from_bytes(*status.node.node_id.as_bytes()),
            network_id: network_id(status.node.anchor),
            display_name: status.display_name.clone(),
            has_device_alias: status.has_device_alias,
        }
    }
}

fn network_id(anchor: crate::management_auth::NetworkAnchor) -> NetworkId {
    NetworkId {
        root: VerifyingKeyId::from_bytes(*anchor.root.as_bytes()),
        genesis: DigestId::from_bytes(*anchor.genesis.as_bytes()),
    }
}

/// Requests fail fast on contention. A receipt, unlike a request, cannot be
/// retried by the caller and queues behind the current transition.
#[derive(Default)]
struct Exclusive(tokio::sync::Mutex<()>);

impl Exclusive {
    fn begin(&self) -> ApiResult<tokio::sync::MutexGuard<'_, ()>> {
        self.0
            .try_lock()
            .map_err(|_| error(Code::Busy, "another LocalAPI update is in progress"))
    }
}

pub type ApiResult<T = Response> = Result<T, Failure>;

#[derive(Debug)]
pub struct LocalApiError(Code, String);

pub(crate) use LocalApiError as Failure;

impl LocalApiError {
    pub fn code(&self) -> LocalApiErrorCode {
        self.0
    }

    pub fn new(code: LocalApiErrorCode, message: impl Into<String>) -> Self {
        Self(code, message.into())
    }

    /// Standalone hosts can receive the native commit markers directly.
    pub fn is_saved_apply_pending(err: &(dyn std::error::Error + 'static)) -> bool {
        err.is::<crate::virtual_network::CommittedPolicyApplyError>()
            || err.is::<crate::native_services::ApplyPending>()
            || err
                .downcast_ref::<Self>()
                .is_some_and(|failure| failure.code() == Code::SavedApplyPending)
    }

    pub fn recovery_save(err: ClientError) -> Self {
        use crate::native_client::RecoverySaveConflict;

        match err.downcast_ref::<RecoverySaveConflict>() {
            Some(RecoverySaveConflict::StaleOrigin) => error(
                Code::Conflict,
                "the node changed; export the recovery card again",
            ),
            Some(RecoverySaveConflict::DeliveryRequired) => {
                error(Code::Conflict, "export the recovery card first")
            }
            None => failed("could not update recovery card save status")(err),
        }
    }
}

impl std::fmt::Display for LocalApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.1)
    }
}

impl std::error::Error for LocalApiError {}

impl From<LocalApiError> for UserControlResponse {
    fn from(LocalApiError(code, message): LocalApiError) -> Self {
        let encoded = serde_json::to_value(code).expect("unit LocalAPI error code");
        Self::CodedError {
            code: encoded
                .as_str()
                .expect("string LocalAPI error code")
                .to_owned(),
            message,
        }
    }
}

impl From<Failure> for Response {
    fn from(Failure(code, message): Failure) -> Self {
        Self::Error { code, message }
    }
}

pub(crate) fn error(code: Code, message: impl Into<String>) -> Failure {
    LocalApiError::new(code, message)
}

fn invalid(message: &'static str) -> Failure {
    error(Code::InvalidArgument, message)
}

fn policy_failure(message: &'static str) -> impl FnOnce(ClientError) -> Failure {
    move |err| {
        if LocalApiError::is_saved_apply_pending(err.as_ref()) {
            return error(
                Code::SavedApplyPending,
                "Settings saved, but runtime activation is pending. Re-read status instead of repeating the write.",
            );
        }
        failed(message)(err)
    }
}

pub(crate) fn failed(message: &'static str) -> impl FnOnce(ClientError) -> Failure {
    // SDK errors can include capability text, paths, or remote-supplied data.
    // Return the failed operation, not an unreviewed SDK error chain.
    move |err| {
        tracing::warn!(operation = message, error = %err, "local API host operation failed");
        error(Code::Internal, message)
    }
}

pub(crate) fn access_tier_allows(caller: LocalApiAccessTier, required: LocalApiAccessTier) -> bool {
    matches!(
        (caller, required),
        (Admin, _) | (_, ReadOnly) | (Operator, Operator)
    )
}

/// A grant owns exactly one operation; it cannot be cloned or reused for another.
struct Grant {
    tier: LocalApiAccessTier,
    request: Request,
}

struct LocalControl {
    host: LocalApiHostMode,
}

impl LocalControl {
    fn authorize(&self, tier: LocalApiAccessTier, request: Request) -> ApiResult<Grant> {
        let req = &request;
        if unix_diagnostics_only(self.host, tier)
            && !matches!(
                req,
                Request::Ping { .. }
                    | Request::Status
                    | Request::Peers
                    | Request::PeerPing { .. }
                    | Request::Netcheck
                    | Request::VirtualNetworkStatus
                    | Request::SubnetRoutes
                    | Request::SubnetConflicts { .. }
                    | Request::VirtualNetworkAclBy { .. }
                    | Request::VirtualNetworkAcl { .. }
                    | Request::NetworkPolicyGet
                    | Request::NetworkPrefsGet
                    | Request::DailySubprefsGet
            )
        {
            return Err(error(
                Code::PermissionDenied,
                "this LocalAPI caller only has diagnostic access",
            ));
        }
        let required = match req {
            Request::Ping { .. }
            | Request::Status
            | Request::Peers
            | Request::PeerPing { .. }
            | Request::Netcheck
            | Request::Links {
                throughput: false, ..
            }
            | Request::ListRequests
            | Request::AclGet
            | Request::HostLocalAcl
            | Request::ProviderRules
            | Request::ServeList
            | Request::ForwardList
            | Request::FilesList
            | Request::ExportRedactedLog { .. }
            | Request::VirtualNetworkStatus
            | Request::SubnetRoutes
            | Request::SubnetConflicts { .. }
            | Request::VirtualNetworkAclBy { .. }
            | Request::VirtualNetworkAcl { .. }
            | Request::NetworkPolicyGet
            | Request::NetworkPrefsGet
            | Request::DailySubprefsGet
            | Request::TerminalEnvironments => ReadOnly,

            Request::Up
            | Request::Down
            | Request::PairCancel
            | Request::SetConfig(
                ConfigEdit::SetAlias { .. }
                | ConfigEdit::UseSystemName {}
                | ConfigEdit::SetPortMapping { .. },
            )
            | Request::InviteOneTime
            | Request::InvitePrecode { .. }
            | Request::InviteGuest { .. }
            | Request::ApproveRequest { .. }
            | Request::RejectRequest { .. }
            | Request::AclSetService { .. }
            | Request::AclSetPeerRule { .. }
            | Request::ServeAdd { .. }
            | Request::ServeRemove { .. }
            | Request::ForwardAddBg { .. }
            | Request::ForwardRemove { .. }
            | Request::FileApprove { .. }
            | Request::FileReject { .. }
            | Request::FileCancel { .. }
            | Request::FileResume { .. }
            | Request::FileAbandon { .. }
            | Request::OpenStream { .. }
            | Request::StreamResize { .. }
            | Request::StreamClose { .. }
            | Request::SetVirtualNetworkEnabled { .. }
            | Request::ClaimVirtualIp { .. }
            | Request::AcceptSubnetRoute { .. }
            | Request::AdvertiseSubnetRoute { .. }
            | Request::WithdrawSubnetRoute { .. }
            | Request::WithdrawSubnetRouteBy { .. }
            | Request::SetVirtualIpRuleBy { .. }
            | Request::SetSubnetRuleBy { .. }
            // The dispatcher requires Admin if the provider is not this client.
            | Request::SetVirtualIpRule { .. }
            | Request::SetSubnetRule { .. }
            | Request::ProbeCustomNode { .. }
            | Request::NetworkPrefsSet { .. }
            | Request::ReprobeMemberDirect { .. }
            | Request::DailySubprefsSet { .. }
            | Request::CreateTerminalWorkspace { .. }
            | Request::ConfigureTerminalProvider { .. }
            | Request::ConfigureWebOrigins { .. }
            | Request::OpenWebProxy { .. }
            | Request::CloseWebProxy { .. } => Operator,

            Request::Init { .. }
            | Request::NetworkPolicySet { .. }
            | Request::NetworkPolicyResetOfficial
            | Request::RecordRecoveryCardDelivery { .. }
            | Request::AcknowledgeRecoverySaved
            | Request::PairStart { .. }
            | Request::PairCurrent
            | Request::Join { .. }
            | Request::SetConfig(ConfigEdit::SetOperator { .. } | ConfigEdit::ClearOperator {})
            | Request::OpenArchive { .. }
            | Request::RecoveryCardExport { .. }
            | Request::RecoveryCardExportPaper { .. }
            | Request::LeaveNetwork { .. }
            | Request::ReapplyAfterRemoval
            | Request::AdminAction { .. }
            | Request::SetVirtualNetworkPool { .. }
            | Request::ApproveSubnetRoute { .. }
            | Request::ApproveSubnetRouteBy { .. }
            | Request::RevokeSubnetRoute { .. }
            | Request::Links {
                throughput: true, ..
            } => Admin,
        };
        if access_tier_allows(tier, required) {
            Ok(Grant { tier, request })
        } else {
            Err(error(
                Code::PermissionDenied,
                "this operation is not permitted for the authenticated caller",
            ))
        }
    }
}

fn unix_diagnostics_only(host: LocalApiHostMode, tier: LocalApiAccessTier) -> bool {
    host == LocalApiHostMode::UnixDaemon && tier == ReadOnly
}

/// Existing includes partial state: only an open or recovery may use that directory.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum NodeDirectory {
    Fresh { node_dir: PathBuf },
    Existing { node_dir: PathBuf },
}

#[cfg(unix)]
impl NodeDirectory {
    /// The daemon leases this path even before a fresh node is created.
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Fresh { node_dir } | Self::Existing { node_dir } => node_dir,
        }
    }
}

/// Select the nested identity first, but never let an empty nested directory
/// hide a flat identity. Probing neither creates directories nor follows links.
pub(crate) fn resolve_node_directory(data_dir: &Path) -> io::Result<NodeDirectory> {
    let nested = data_dir.join("node");
    let flat_state = has_node_markers(data_dir)?;
    if has_node_markers(&nested)? {
        Ok(NodeDirectory::Existing { node_dir: nested })
    } else if flat_state {
        Ok(NodeDirectory::Existing {
            node_dir: data_dir.to_owned(),
        })
    } else {
        Ok(NodeDirectory::Fresh { node_dir: nested })
    }
}

fn has_node_markers(dir: &Path) -> io::Result<bool> {
    let inspect_error = |err: io::Error| {
        io::Error::new(
            err.kind(),
            format!("cannot inspect '{}': {err}", dir.display()),
        )
    };
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("node state path '{}' is not a directory", dir.display()),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(inspect_error(err)),
    }

    // Inspect names, not file contents: even a damaged marker is evidence
    // of an identity. Service logs, config and the sibling HostLease are not.
    for entry in fs::read_dir(dir).map_err(inspect_error)? {
        let name = entry.map_err(inspect_error)?.file_name();
        let name = name.to_string_lossy();
        if is_node_marker_name(&name) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns true for persisted node-identity / ledger files that belong to a
/// node instance rather than host service configuration or received user files.
pub(crate) fn is_node_marker_name(name: &str) -> bool {
    const MARKERS: &[&str] = &[
        "node.key",
        "identity.key",
        "network.anchor",
        "anchor",
        "management.db",
        "management.sqlite",
        "management.sqlite-wal",
        "management.sqlite-shm",
        "management.sqlite-journal",
        "genesis.credential",
        "admission.secret",
        "admission.material",
        "client.invitation",
        "join.invitation",
        "recovery.binding",
        "client.recovery-save",
        "device.operations",
        "credential.custody",
        "credential.custody-check",
        "services.records",
        "services.guest-invitation",
        "resources.json",
        "maintenance.contacts.json",
        "device-names.json",
        "migration-target",
    ];
    let lower = name.to_ascii_lowercase();
    MARKERS.contains(&lower.as_str())
        || lower.starts_with("migration.")
        || lower.starts_with("replacement.")
        || lower.starts_with("rotation.material.")
}

/// A host may pin a leased node path or supply protected staging storage.
pub(crate) trait NodeStore: Send + Sync {
    fn inspect(&self, data_dir: &Path) -> io::Result<NodeDirectory>;

    fn file_staging_directory(&self, data_dir: &Path) -> io::Result<PathBuf> {
        Ok(data_dir.to_owned())
    }
}

struct ProfileStore;

impl NodeStore for ProfileStore {
    fn inspect(&self, data_dir: &Path) -> io::Result<NodeDirectory> {
        resolve_node_directory(data_dir)
    }
}

/// A host-managed delegation is read afresh, never captured when a pipe opens.
pub(crate) trait OperatorIdentity: Send + Sync {
    fn live_operator(&self, data_dir: &Path) -> Option<String>;
    fn is_current_operator(&self, data_dir: &Path, caller_id: &str) -> bool;
}

fn local_node_directory(store: &dyn NodeStore, data_dir: &Path) -> ApiResult<NodeDirectory> {
    store
        .inspect(data_dir)
        .map_err(|err| failed("could not inspect the saved node")(err.into()))
}

fn idle_node(probe: &ApiResult<NodeDirectory>) -> Node {
    match probe {
        Ok(NodeDirectory::Fresh { .. }) => Node::Unconfigured,
        Ok(NodeDirectory::Existing { .. }) | Err(_) => Node::Down(None),
    }
}

impl LocalApiServer {
    pub fn unconfigured(
        data_dir: PathBuf,
        host_mode: LocalApiHostMode,
        operator: Option<String>,
        leases: local_frame::LeaseRegistry,
    ) -> Self {
        Self::new(data_dir, host_mode, operator, leases, Node::Unconfigured)
    }

    pub fn with_client(
        client: Arc<NativeClient>,
        data_dir: PathBuf,
        host_mode: LocalApiHostMode,
        operator: Option<String>,
        leases: local_frame::LeaseRegistry,
    ) -> Self {
        let mut server = Self::unconfigured(data_dir, host_mode, operator, leases);
        let active = server.generation(client);
        // Standalone hosts can start before the first LocalAPI connection.
        // A server constructed outside Tokio starts at its async entry point.
        let start_now = host_mode == LocalApiHostMode::Standalone
            && tokio::runtime::Handle::try_current().is_ok();
        let state = Arc::get_mut(&mut server.state)
            .expect("new server")
            .get_mut();
        state.node = Node::Running(active.clone());
        state.start_saved_work = !start_now;
        if start_now {
            server.start_generation(active);
        }
        server
    }

    fn new(
        data_dir: PathBuf,
        host_mode: LocalApiHostMode,
        operator: Option<String>,
        leases: local_frame::LeaseRegistry,
        node: Node,
    ) -> Self {
        let (operator, operator_is_configured) = if host_mode == LocalApiHostMode::WindowsService {
            (None, false)
        } else {
            match Self::load_operator(&data_dir) {
                Ok(Some(persisted)) => (persisted, true),
                Ok(None) => {
                    let configured = operator.is_some();
                    (operator, configured)
                }
                Err(_) => (None, true), // Fail closed on an unreadable stored policy.
            }
        };
        Self {
            data_dir,
            spool_budget: &crate::spool_file::SPOOL_BUDGET,
            store: Arc::new(ProfileStore),
            identity: None,
            host_mode,
            host_hooks: None,
            #[cfg(unix)]
            operator_transport: None,
            leases,
            state: Arc::new(RwLock::new(State {
                node,
                start_saved_work: false,
                operator,
                operator_is_configured,
                operator_epoch: CancellationToken::new(),
            })),
            transition: Arc::default(),
            archive: Arc::default(),
            serve_update: Arc::default(),
            log: Arc::default(),
            lifecycle: Arc::default(),
        }
    }

    pub(crate) fn with_service_adapter(
        mut self,
        adapter: impl NodeStore + OperatorIdentity + 'static,
    ) -> Self {
        if self.host_mode == LocalApiHostMode::WindowsService {
            let adapter = Arc::new(adapter);
            self.identity = Some(adapter.clone());
            self.store = adapter;
        }
        self
    }

    pub fn with_host_hooks(mut self, hooks: Arc<dyn LocalApiHostHooks>) -> Self {
        self.host_hooks = Some(hooks);
        self
    }

    #[cfg(unix)]
    pub(crate) fn with_unix_transport(
        mut self,
        store: impl NodeStore + 'static,
        operator_transport: impl OperatorTransportPolicy + 'static,
    ) -> Self {
        self.store = Arc::new(store);
        self.operator_transport = Some(Arc::new(operator_transport));
        self
    }

    #[cfg(unix)]
    pub(crate) async fn unix_operator(&self) -> (Option<u32>, CancellationToken) {
        let state = self.state.read().await;
        (
            operator_uid(state.operator.as_deref()),
            state.operator_epoch.clone(),
        )
    }

    #[cfg(unix)]
    pub(crate) fn unix_socket_publicly_traversable(&self) -> bool {
        self.operator_transport
            .as_ref()
            .is_some_and(|transport| transport.publicly_traversable())
    }

    /// The listener can use this in its authentication callback to classify a
    /// caller against the current policy. Outer None means no persisted policy;
    /// Some(None) means an administrator explicitly cleared the operator.
    pub fn load_operator(data_dir: &Path) -> io::Result<Option<Option<String>>> {
        match std::fs::read(data_dir.join(OPERATOR_SETTINGS)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(io::Error::other),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn node_directory(&self) -> ApiResult<NodeDirectory> {
        local_node_directory(self.store.as_ref(), &self.data_dir)
    }

    fn fresh_node_dir(&self) -> ApiResult<PathBuf> {
        match self.node_directory()? {
            NodeDirectory::Fresh { node_dir } => Ok(node_dir),
            NodeDirectory::Existing { .. } => Err(error(
                Code::Conflict,
                "saved node state exists; reopen or recover it before onboarding",
            )),
        }
    }

    fn saved_node_dir(&self) -> ApiResult<PathBuf> {
        match self.node_directory()? {
            NodeDirectory::Existing { node_dir } => Ok(node_dir),
            NodeDirectory::Fresh { .. } => {
                Err(error(Code::Unconfigured, "initialize or join a node first"))
            }
        }
    }

    async fn read_policy<T: Send + 'static>(
        &self,
        inspect: impl FnOnce(&dyn OperatorIdentity, &Path) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let identity = self.identity.clone()?;
        let directory = self.data_dir.clone();
        let permit = READERS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            inspect(identity.as_ref(), &directory)
        })
        .await
        .ok()?
    }

    async fn admission_snapshot(&self) -> (Option<String>, CancellationToken) {
        let (operator, epoch) = {
            let state = self.state.read().await;
            (state.operator.clone(), state.operator_epoch.clone())
        };
        if self.host_mode == LocalApiHostMode::WindowsService {
            let sid = self
                .read_policy(|identity, dir| identity.live_operator(dir))
                .await;
            (sid, epoch)
        } else {
            (operator, epoch)
        }
    }

    // The transport still owns OS identity and console checks. Validate an
    // Operator against exactly the observation passed to its classifier.
    async fn admission_tier(
        &self,
        context: &LocalApiConnectionContext,
        operator: Option<&str>,
    ) -> LocalApiAccessTier {
        if self.host_mode != LocalApiHostMode::WindowsService {
            return self.effective_tier(context).await;
        }
        if context.tier == Operator
            && !operator.is_some_and(|sid| sid.eq_ignore_ascii_case(&context.caller_id))
        {
            return ReadOnly;
        }
        context.tier
    }

    async fn effective_tier(&self, context: &LocalApiConnectionContext) -> LocalApiAccessTier {
        if context.tier != Operator {
            return context.tier;
        }
        if self.host_mode == LocalApiHostMode::WindowsService {
            let caller = context.caller_id.clone();
            return if self
                .read_policy(move |identity, dir| Some(identity.is_current_operator(dir, &caller)))
                .await
                == Some(true)
            {
                Operator
            } else {
                ReadOnly
            };
        }
        let state = self.state.read().await;
        // An older listener may cache its initial classification. The engine
        // can revoke that grant, but must never promote a listener's ReadOnly
        // result: the listener owns session/console and kernel-identity checks.
        let caller = context
            .caller_id
            .strip_prefix("uid:")
            .and_then(|id| id.split(':').next())
            .unwrap_or(&context.caller_id);
        if state.operator_is_configured
            && !state
                .operator
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(caller))
        {
            ReadOnly
        } else {
            Operator
        }
    }

    /// Resolve the client and its generation signal together. Long-lived
    /// transports must stop on `cancel` and resolve again on reconnect.
    pub(crate) async fn active(&self) -> ApiResult<LocalApiLiveClient> {
        if let Some(hooks) = &self.host_hooks {
            return match hooks.node() {
                LocalApiHostNode::Running(active) => Ok(active),
                LocalApiHostNode::Inactive(Stage::Down) => Err(error(
                    Code::NotRunning,
                    "the node is down; run Up to resume it",
                )),
                LocalApiHostNode::Inactive(Stage::Starting) => {
                    Err(error(Code::Busy, "the node is changing state"))
                }
                LocalApiHostNode::Inactive(_) => {
                    Err(error(Code::Unconfigured, "the node is not configured"))
                }
            };
        }
        match &self.state.read().await.node {
            Node::Running(active) => Ok(active.clone()),
            Node::Unconfigured | Node::Pairing(_) => {
                Err(error(Code::Unconfigured, "the node is not configured"))
            }
            Node::Starting => Err(error(Code::Busy, "the node is changing state")),
            Node::Down(_) => Err(error(
                Code::NotRunning,
                "the node is down; run Up to resume it",
            )),
        }
    }

    async fn status(&self, tier: LocalApiAccessTier) -> Response {
        let host_operator = if self.host_mode == LocalApiHostMode::WindowsService {
            self.read_policy(|identity, dir| identity.live_operator(dir))
                .await
        } else {
            None
        };
        self.status_with_operator(tier, host_operator).await
    }

    async fn status_with_operator(
        &self,
        tier: LocalApiAccessTier,
        host_operator: Option<String>,
    ) -> Response {
        let state = self.state.read().await;
        let mut snapshot = LocalApiStatusDto {
            stage: Stage::Unconfigured,
            run_id: None,
            guest_phase: None,
            node_id: None,
            network_id: None,
            host_mode: self.host_mode,
            access_tier: tier,
            operator: if unix_diagnostics_only(self.host_mode, tier) {
                None
            } else if self.host_mode == LocalApiHostMode::WindowsService {
                host_operator
            } else {
                state.operator.clone()
            },
            display_name: None,
            has_device_alias: false,
            active_services: Vec::new(),
            notifications: NotificationHostStatus::default(),
            port_mapping: None,
            pending_actions: Vec::new(),
        };
        let active = if let Some(hooks) = &self.host_hooks {
            match hooks.node() {
                LocalApiHostNode::Running(active) => Some(active),
                LocalApiHostNode::Inactive(stage) => {
                    snapshot.stage = stage;
                    None
                }
            }
        } else {
            match &state.node {
                Node::Unconfigured => None,
                Node::Starting => {
                    snapshot.stage = Stage::Starting;
                    None
                }
                Node::Pairing(_) => {
                    snapshot.stage = Stage::Pairing;
                    None
                }
                Node::Down(identity) => {
                    snapshot.stage = Stage::Down;
                    if let Some(identity) = identity {
                        set_identity(&mut snapshot, identity.clone());
                    }
                    None
                }
                Node::Running(active) => Some(active.clone()),
            }
        };
        drop(state);
        if let Some(active) = active {
            let membership = match active.client.membership_view(ViewScope::Members).await {
                Ok(read) => read,
                Err(err) => return failed("could not read membership status")(err).into(),
            };
            snapshot.node_id = Some(NodeId::from_bytes(*membership.node_id.as_bytes()));
            snapshot.network_id = Some(network_id(membership.anchor));
            snapshot.display_name = membership.display_name;
            snapshot.has_device_alias = membership.has_device_alias;
            if let MembershipStage::Guest(phase) = membership.view.stage {
                snapshot.guest_phase = Some(phase);
            }
            snapshot.stage = match membership.view.stage {
                _ if active.cancel.is_cancelled() => Stage::Down,
                MembershipStage::Removed => {
                    snapshot
                        .pending_actions
                        .push(LocalApiPendingAction::ReapplyAfterRemoval);
                    Stage::Removed
                }
                MembershipStage::Rejected => Stage::Rejected,
                MembershipStage::RestoringAuthorization => Stage::RestoringAuthorization,
                MembershipStage::Contacting => Stage::Contacting,
                MembershipStage::AwaitingApproval => {
                    snapshot
                        .pending_actions
                        .push(LocalApiPendingAction::AdmissionApproval);
                    Stage::WaitingApproval
                }
                MembershipStage::Joining => Stage::Joining,
                MembershipStage::RecoveryRequired => {
                    // The creator is running; card custody is a separate pending action.
                    let action = if membership.recovery_exported == Some(true) {
                        LocalApiPendingAction::ConfirmRecoveryCard
                    } else {
                        LocalApiPendingAction::RecoveryCardExport
                    };
                    snapshot.pending_actions.push(action);
                    Stage::Running
                }
                MembershipStage::Guest(_) | MembershipStage::Ready => Stage::Running,
            };
            if snapshot.stage != Stage::Down {
                snapshot.run_id = Some(active.run_id);
                snapshot.notifications = active.client.notification_status();
                snapshot.port_mapping = active
                    .client
                    .port_mapping_status()
                    .await
                    .ok()
                    .map(Into::into);
            }
            if snapshot.stage == Stage::Running && membership.view.stage.is_ready() {
                snapshot.active_services = commands::active_services(&active.client).await;
            }
        }
        Response::Status { snapshot }
    }

    #[cfg(unix)]
    pub(crate) fn new_down(
        data_dir: PathBuf,
        operator: Option<String>,
        leases: local_frame::LeaseRegistry,
    ) -> Self {
        Self::new(
            data_dir,
            LocalApiHostMode::UnixDaemon,
            operator,
            leases,
            Node::Down(None),
        )
    }

    pub(crate) async fn start_saved_generation(&self) {
        if self.host_hooks.is_some() {
            return;
        }
        let mut state = self.state.write().await;
        if std::mem::take(&mut state.start_saved_work)
            && let Node::Running(active) = &state.node
        {
            self.start_generation(active.clone());
        }
    }

    fn generation(&self, client: Arc<NativeClient>) -> Active {
        client.set_virtual_network_service_mode(self.host_mode == LocalApiHostMode::WindowsService);
        Active {
            run_id: NodeRunId(rand::random()),
            client,
            cancel: self.lifecycle.stop.child_token(),
        }
    }

    async fn publish_client(&self, client: NativeClient) {
        let active = self.generation(Arc::new(client));
        self.state.write().await.node = Node::Running(active.clone());
        self.start_generation(active);
    }

    fn start_generation(&self, active: Active) {
        let _ = self.lifecycle.spawn(generation_work(active));
    }

    #[cfg(unix)]
    pub(crate) fn stop_accepting_lifecycle_work(&self) {
        self.lifecycle.close();
    }

    /// Stop new lifecycle work and drain in-flight disk and SDK mutations.
    /// Dropping one of these futures could strand a half-published generation.
    pub async fn shutdown(&self) {
        self.lifecycle.close();
        self.lifecycle.tasks.wait().await;
        let _retirement = self.lifecycle.retirement.lock().await;
        if self.host_hooks.is_none() {
            let _ = self.down().await;
        }
    }

    fn control(&self) -> LocalControl {
        LocalControl {
            host: self.host_mode,
        }
    }

    async fn dispatch_tracked(
        &self,
        grant: Grant,
        operator_epoch: Option<CancellationToken>,
    ) -> ApiResult {
        let request = &grant.request;
        let tracked = matches!(request, Request::SetConfig(_))
            || self.host_hooks.is_none()
                && matches!(
                    request,
                    Request::Init { .. }
                        | Request::Join { .. }
                        | Request::Up
                        | Request::Down
                        | Request::PairStart { .. }
                        | Request::PairCancel
                        | Request::RecordRecoveryCardDelivery { .. }
                        | Request::AcknowledgeRecoverySaved
                        | Request::LeaveNetwork { .. }
                        | Request::ReapplyAfterRemoval
                );
        if !tracked {
            return self.dispatch(grant, 0, None).await;
        }
        let server = self.clone();
        let task = self.lifecycle.spawn(async move {
            if server.lifecycle.stop.is_cancelled() {
                return Err(error(Code::Cancelled, "the daemon is shutting down"));
            }
            if operator_epoch.is_some_and(|epoch| epoch.is_cancelled()) {
                return Err(error(Code::PermissionDenied, "operator changed"));
            }
            server.dispatch(grant, 0, None).await
        })?;
        task.await
            .map_err(|_| error(Code::Internal, "LocalAPI lifecycle worker stopped"))?
    }

    async fn initialize(&self, request: &Request) -> ApiResult {
        let initialization = LocalApiInitialization::parse(request)?;
        let dir = {
            let mut state = self.state.write().await;
            if !matches!(state.node, Node::Unconfigured) {
                return Err(error(
                    Code::Conflict,
                    "the node already exists or is pairing",
                ));
            }
            let dir = self.fresh_node_dir()?;
            state.node = Node::Starting;
            dir
        };
        match initialization.open(&dir).await {
            Ok(client) => {
                self.publish_client(client).await;
                Ok(Response::Ok)
            }
            Err(_) => {
                self.restore_idle().await?;
                Err(error(Code::Internal, "could not initialize the node"))
            }
        }
    }

    async fn restore_idle(&self) -> ApiResult<()> {
        let probe = self.node_directory();
        self.state.write().await.node = idle_node(&probe);
        probe.map(|_| ())
    }

    async fn up(&self) -> ApiResult {
        let (dir, previous) = {
            let mut state = self.state.write().await;
            match &state.node {
                Node::Running(_) => return Ok(Response::Ok),
                Node::Down(_) | Node::Unconfigured => {}
                _ => return Err(error(Code::Conflict, "finish or cancel pairing first")),
            }
            (
                self.saved_node_dir()?,
                std::mem::replace(&mut state.node, Node::Starting),
            )
        };
        let service_mode = self.host_mode == LocalApiHostMode::WindowsService;
        match NativeClient::open_with_service_mode(dir, BIND, service_mode).await {
            Ok(client) => {
                self.publish_client(client).await;
                Ok(Response::Ok)
            }
            Err(_) => {
                self.state.write().await.node = previous;
                Err(error(Code::Internal, "could not reopen the saved node"))
            }
        }
    }

    async fn take_running(&self) -> ApiResult<Active> {
        let mut state = self.state.write().await;
        let Node::Running(_) = state.node else {
            return Err(error(Code::NotRunning, "the node is not running"));
        };
        let Node::Running(active) = std::mem::replace(&mut state.node, Node::Starting) else {
            unreachable!()
        };
        active.cancel.cancel();
        Ok(active)
    }

    async fn down(&self) -> ApiResult {
        if matches!(self.state.read().await.node, Node::Down(_)) {
            return Ok(Response::Ok);
        }
        if matches!(self.state.read().await.node, Node::Pairing(_)) {
            return self.pair_cancel().await;
        }
        let active = self.take_running().await?;
        let identity = Identity::from(&active.client.status().await);
        // Pre-opened hosts can retain an Arc. Stop the underlying runtime, not
        // just our reference. Retiring does not rewrite provider preferences.
        let retired = retire(&active.client).await;
        self.state.write().await.node = Node::Down(Some(identity));
        retired.map_err(failed("could not completely stop the node"))?;
        Ok(Response::Ok)
    }

    async fn pair_current(&self) -> ApiResult {
        let state = self.state.read().await;
        let pairing_text = match &state.node {
            Node::Pairing(pairing) => pairing
                .current_information()
                .and_then(|info| info.map(|info| info.text()).transpose())
                .map_err(|_| error(Code::Internal, "could not encode pairing information"))?
                .map(Into::into),
            _ => None,
        };
        Ok(Response::CurrentPairing { pairing_text })
    }

    async fn pair_start(&self, alias: &Option<String>) -> ApiResult {
        let alias = commands::alias(alias)?;
        let dir = {
            let mut state = self.state.write().await;
            match &state.node {
                Node::Pairing(pairing) => return pairing_started(pairing),
                Node::Unconfigured => {}
                _ => {
                    return Err(error(
                        Code::Conflict,
                        "pairing requires an unconfigured node",
                    ));
                }
            }
            let dir = self.fresh_node_dir()?;
            state.node = Node::Starting;
            dir
        };
        match NativePairing::start_named(&dir, BIND, Default::default(), alias).await {
            Ok(pairing) => {
                let result = pairing_started(&pairing);
                let completion = pairing.completion();
                self.state.write().await.node = Node::Pairing(pairing);
                drop(self.watch_pairing(completion)?);
                result
            }
            Err(_) => {
                self.restore_idle().await?;
                Err(error(Code::Internal, "could not start pairing"))
            }
        }
    }

    fn watch_pairing(
        &self,
        completion: impl Future<Output = Option<PairingReceipt>> + Send + 'static,
    ) -> ApiResult<tokio::task::JoinHandle<()>> {
        let state = Arc::downgrade(&self.state);
        let transition = self.transition.clone();
        let lifecycle = self.lifecycle.clone();
        let service_mode = self.host_mode == LocalApiHostMode::WindowsService;
        let log = self.log.clone();
        self.lifecycle.spawn(async move {
            let Some(receipt) = (tokio::select! {
                _ = lifecycle.stop.cancelled() => return,
                receipt = completion => receipt,
            }) else {
                return;
            };
            let _exclusive = transition.0.lock().await;
            let Some(state) = state.upgrade() else { return };
            let pairing = {
                let mut state = state.write().await;
                if lifecycle.stop.is_cancelled() {
                    return;
                }
                let Some(pairing) = state.node.take_pairing(Some(&receipt)) else {
                    return;
                };
                pairing
            };
            let host = crate::native_client::NativeHostCapabilities {
                windows_service: service_mode,
                ..Default::default()
            };
            match pairing.activate(BIND, host).await {
                Ok((client, _)) => {
                    let active = Active {
                        run_id: NodeRunId(rand::random()),
                        client: Arc::new(client),
                        cancel: lifecycle.stop.child_token(),
                    };
                    state.write().await.node = Node::Running(active.clone());
                    let _ = lifecycle.spawn(generation_work(active));
                }
                Err(error) => {
                    tracing::warn!(%error, "could not reopen paired node");
                    append_log(
                        &log,
                        "Pairing: could not reopen saved node; retry Up\n".into(),
                    );
                    state.write().await.node = Node::Down(None);
                }
            }
        })
    }

    async fn pair_cancel(&self) -> ApiResult {
        let pairing = {
            let mut state = self.state.write().await;
            let Some(pairing) = state.node.take_pairing(None) else {
                return Ok(Response::Ok);
            };
            pairing
        };
        let stopped = pairing.close().await;
        self.state.write().await.node = match stopped {
            Ok(PairingProfile::Fresh) => Node::Unconfigured,
            _ => Node::Down(None),
        };
        stopped.map_err(failed("could not stop pairing"))?;
        Ok(Response::Ok)
    }

    async fn set_alias(&self, alias: &str) -> ApiResult {
        crate::native_client::DeviceAlias::new(alias)
            .map_err(|_| invalid("invalid device alias"))?;
        let active = self.active().await?;
        let alias = alias.to_owned();
        let handle = tokio::runtime::Handle::current();
        // The lifecycle task retains the transition guard until the write
        // settles, even when the requesting connection goes away.
        tokio::task::spawn_blocking(move || {
            handle.block_on(active.client.set_device_display_name(&alias))
        })
        .await
        .map_err(|_| error(Code::Internal, "device alias worker stopped"))?
        .map_err(failed("could not save the device alias"))?;
        Ok(Response::Ok)
    }

    async fn set_operator(&self, operator: Option<&str>) -> ApiResult {
        let operator_update = operator
            .map(|value| parse_operator(self.host_mode, value))
            .transpose()?;
        #[cfg(unix)]
        if let Some(transport) = &self.operator_transport {
            transport
                .validate_operator(operator_uid(operator_update.as_deref()))
                .map_err(|message| error(Code::InvalidArgument, message))?;
        }
        let dir = self.data_dir.clone();
        let saved = operator_update.clone();
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            let encoded = serde_json::to_vec(&saved).map_err(io::Error::other)?;
            crate::native_files::write_private_atomic(&dir.join(OPERATOR_SETTINGS), &encoded)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| error(Code::Internal, "could not save the LocalAPI operator"))?;
        let mut state = self.state.write().await;
        state.operator_epoch.cancel();
        state.operator_epoch = CancellationToken::new();
        state.operator = operator_update;
        state.operator_is_configured = true;
        #[cfg(unix)]
        if let Some(transport) = &self.operator_transport {
            transport
                .update_permissions(operator_uid(state.operator.as_deref()))
                .map_err(|_| {
                    error(
                        Code::Internal,
                        "operator saved, but socket permissions could not be updated",
                    )
                })?;
        }
        Ok(Response::Ok)
    }

    // A companion projection is a single authenticated read. Buffer each
    // typed section until the generation fence passes, then write separate
    // MCIP frames so a full inventory need not fit one aggregate frame.
    #[cfg(target_os = "linux")]
    async fn unix_sections(
        &self,
        tier: LocalApiAccessTier,
        wait: bool,
        previous: &mut Option<UnixCursor>,
    ) -> ApiResult<Vec<UnixSection>> {
        let active = self.active().await.ok();
        if wait && let (Some(active), Some(cursor)) = (&active, previous.as_ref()) {
            let client = &active.client;
            let runtime = client.runtime();
            let mut changes = client.state_changes();
            if cursor.generation.ptr_eq(&Arc::downgrade(&runtime))
                && cursor.tier == tier
                && changes.borrow_and_update().revision == cursor.revision
            {
                tokio::select! {
                    _ = active.cancel.cancelled() => {}
                    _ = changes.changed() => {}
                    _ = runtime.files.tasks.changed_since(cursor.files), if tier != ReadOnly => {}
                    // Links and forwarding counters have no change cursor.
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        }
        let cursor = active.as_ref().map(|active| {
            let runtime = active.client.runtime();
            UnixCursor {
                generation: Arc::downgrade(&runtime),
                tier,
                revision: active.client.state_changes().borrow().revision,
                files: runtime.files.tasks.revision(),
            }
        });
        let changed = || error(Code::Conflict, "the node changed during refresh");
        let mut sections = Vec::new();
        for request in [
            Request::Status,
            Request::VirtualNetworkStatus,
            Request::FilesList,
            Request::ForwardList,
            Request::ProviderRules,
            Request::HostLocalAcl,
        ] {
            let optional = matches!(
                request,
                Request::FilesList
                    | Request::ForwardList
                    | Request::ProviderRules
                    | Request::HostLocalAcl
            );
            if tier == ReadOnly && optional {
                continue;
            }
            let grant = self.control().authorize(tier, request)?;
            let section = match self.dispatch(grant, SEQUENTIAL_REQUEST_ID, None).await {
                Ok(reply) => reply,
                Err(failure) if optional => failure.into(),
                Err(failure) => return Err(failure),
            };
            let stage = match &section {
                Response::Status { snapshot } => Some(snapshot.stage),
                _ => None,
            };
            sections.push(UnixSection::Reply(section));
            if let Some(stage) = stage {
                if stage != Stage::Running {
                    *previous = None;
                    if stage == Stage::Pairing
                        && let Ok(grant) = self.control().authorize(tier, Request::PairCurrent)
                    {
                        let pairing = self
                            .dispatch(grant, SEQUENTIAL_REQUEST_ID, None)
                            .await
                            .unwrap_or_else(Response::from);
                        sections.push(UnixSection::Reply(pairing));
                    }
                    return Ok(sections);
                }
                let active = active.as_ref().ok_or_else(changed)?;
                let membership = active
                    .client
                    .membership_view(ViewScope::Host)
                    .await
                    .map_err(failed("could not read the host membership"))?;
                if membership.view.cursor != cursor.as_ref().ok_or_else(changed)?.revision {
                    return Err(changed());
                }
                let allowed = self
                    .control()
                    .authorize(tier, Request::ListRequests)
                    .is_ok();
                let online = commands::online_members(&active.client).await;
                sections.push(UnixSection::Membership(
                    membership.view.host_snapshot(allowed, |id| {
                        online.contains(&NodeId::from_bytes(*id.as_bytes()))
                    }),
                ));
            }
        }
        let active = active.ok_or_else(changed)?;
        let cursor = cursor.ok_or_else(changed)?;
        let current = self.active().await.map_err(|_| changed())?;
        if active.run_id != current.run_id
            || !Arc::ptr_eq(&active.client, &current.client)
            || active.cancel.is_cancelled()
            || !cursor
                .generation
                .ptr_eq(&Arc::downgrade(&active.client.runtime()))
            || active.client.state_changes().borrow().revision != cursor.revision
        {
            return Err(changed());
        }
        *previous = Some(cursor);
        Ok(sections)
    }

    pub async fn handle_request(
        &self,
        context: &LocalApiConnectionContext,
        request: LocalApiRequest,
    ) -> LocalApiResponse {
        self.start_saved_generation().await;
        let tier = self.effective_tier(context).await;
        let operation = format!("{request:?}");
        let result = match self.control().authorize(tier, request) {
            Ok(grant) => self.dispatch_tracked(grant, None).await,
            Err(denial) => Err(denial),
        }
        .unwrap_or_else(Response::from);
        self.log_request(tier, &operation, &result);
        result
    }

    /// Dedicated transport entry point. The host supplies verified context via
    /// `authenticate`, called after each request is read and before it runs.
    pub async fn serve_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        &self,
        stream: S,
        mut authenticate: impl FnMut(&S) -> Result<LocalApiConnectionContext, IpcError> + Send,
        shutdown: CancellationToken,
    ) -> Result<(), IpcError> {
        self.serve_authenticated_stream(stream, |stream, _| authenticate(stream), shutdown, None)
            .await
    }

    pub(crate) async fn serve_authenticated_stream<
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    >(
        &self,
        mut stream: S,
        mut authenticate: impl FnMut(&S, Option<&str>) -> Result<LocalApiConnectionContext, IpcError>
        + Send,
        shutdown: CancellationToken,
        idle_operator_epoch: Option<CancellationToken>,
    ) -> Result<(), IpcError> {
        self.start_saved_generation().await;
        let revoked = async {
            match &idle_operator_epoch {
                Some(epoch) => epoch.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(revoked);
        let mut reader = FrameReader::new();
        #[cfg(target_os = "linux")]
        let mut cursor = None;
        loop {
            let (kind, payload) = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                _ = &mut revoked => return Ok(()),
                frame = reader.read_zeroizing_frame_with_limit(&mut stream, FrameLimit::MAX) => {
                    let Some(frame) = connected_frame(frame)? else { return Ok(()) };
                    frame
                }
            };
            if kind != FrameKind::ControlJson {
                return Err(protocol("expected a LocalAPI control request"));
            }
            let (operator, operator_epoch) = self.admission_snapshot().await;
            let context = authenticate(&stream, operator.as_deref())?;
            let tier = self.admission_tier(&context, operator.as_deref()).await;
            let decoded = decode_envelope(&payload);
            #[cfg(target_os = "linux")]
            if decoded.is_err()
                && self.host_mode == LocalApiHostMode::UnixDaemon
                && let Ok(request) = serde_json::from_slice::<UnixRead>(&payload)
            {
                drop(payload);
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Ok(()),
                    _ = &mut revoked => return Ok(()),
                    _ = operator_epoch.cancelled() => return Ok(()),
                    result = async {
                        let sections = match request {
                            UnixRead::UnixSnapshot { wait_for_change } =>
                                self.unix_sections(tier, wait_for_change, &mut cursor).await,
                            UnixRead::OrdinaryInvitation => {
                                // Like the public invitation operations, this read contains
                                // network credentials and requires a qualified local caller.
                                let result = self.unix_ordinary_invitation(tier).await
                                    .unwrap_or_else(Response::from);
                                self.log_request(tier, "OrdinaryInvitation", &result);
                                Ok(vec![UnixSection::Reply(result)])
                            }
                        };
                        for section in sections.unwrap_or_else(|err| vec![UnixSection::Reply(err.into())]) {
                            match section {
                                UnixSection::Reply(response) => respond(&mut stream, SEQUENTIAL_REQUEST_ID, response).await?,
                                UnixSection::Membership(view) => write_json_frame_with_timeout(&mut stream, &view, WRITE_TIMEOUT).await?,
                            }
                        }
                        Ok::<_, IpcError>(())
                    } => result?,
                }
                continue;
            }
            let LocalApiEnvelope {
                request_id,
                request,
            } = decoded?;
            drop(payload);
            if tier == Operator && operator_epoch.is_cancelled() {
                respond(
                    &mut stream,
                    request_id,
                    error(
                        Code::PermissionDenied,
                        "operator changed; retry with current credentials",
                    )
                    .into(),
                )
                .await?;
                continue;
            }
            let operation_name = format!("{request:?}");
            let grant = match self.control().authorize(tier, request) {
                Ok(grant) => grant,
                Err(denial) => {
                    let result = Response::from(denial);
                    self.log_request(tier, &operation_name, &result);
                    respond(&mut stream, request_id, result).await?;
                    continue;
                }
            };
            if let Request::OpenArchive {
                operation,
                passphrase,
            } = grant.request
            {
                let transfer = self.serve_archive(&mut stream, request_id, operation, passphrase);
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Ok(()),
                    result = transfer => result?,
                }
                continue;
            }
            if let Request::OpenStream { stream: spec } = &grant.request {
                return self
                    .serve_dedicated(
                        &mut stream,
                        &mut reader,
                        &mut authenticate,
                        context,
                        tier,
                        &shutdown,
                        request_id,
                        spec,
                        idle_operator_epoch.clone().unwrap_or(operator_epoch),
                        ConnectionLeaseGuard::allocate(self.leases.clone()),
                    )
                    .await;
            }
            if matches!(grant.request, Request::ForwardAddBg { .. }) {
                let prepared = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Ok(()),
                    _ = &mut revoked => return Ok(()),
                    result = self.prepare_background_forward(&grant.request) => result,
                };
                let (result, mut rollback) = match prepared {
                    Ok((result, guard)) => (result, Some(guard)),
                    Err(err) => (err.into(), None),
                };
                self.log_request(tier, "ForwardAddBg", &result);
                let written = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => None,
                    _ = &mut revoked => None,
                    result = respond(&mut stream, request_id, result) => Some(result),
                };
                if let Some(guard) = &mut rollback {
                    if written.as_ref().is_some_and(Result::is_ok) {
                        guard.disarm();
                    } else {
                        guard.stop(false).await;
                    }
                }
                let Some(written) = written else {
                    return Ok(());
                };
                written?;
                continue;
            }

            let result = if matches!(grant.request, Request::Status)
                && self.host_mode == LocalApiHostMode::WindowsService
            {
                // Report the same policy that classified this pipe request.
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Ok(()),
                    status = self.status_with_operator(tier, operator) => Ok(status),
                }
            } else if matches!(
                grant.request,
                Request::PeerPing { .. }
                    | Request::Links {
                        throughput: true,
                        ..
                    }
            ) {
                let (events, mut pending) = tokio::sync::mpsc::channel(16);
                let operation = self.dispatch(grant, request_id, Some(&events));
                tokio::pin!(operation);
                let result = loop {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = &mut revoked => return Ok(()),
                        Some(event) = pending.recv() => send_event(&mut stream, event).await?,
                        result = &mut operation => break result,
                    }
                };
                while let Ok(event) = pending.try_recv() {
                    send_event(&mut stream, event).await?;
                }
                result
            } else {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Ok(()),
                    _ = &mut revoked => return Ok(()),
                    result = self.dispatch_tracked(
                        grant,
                        (tier == Operator).then(|| idle_operator_epoch.clone().unwrap_or(operator_epoch)),
                    ) => result,
                }
            }
            .unwrap_or_else(Response::from);
            self.log_request(tier, &operation_name, &result);
            respond(&mut stream, request_id, result).await?;
        }
    }
    fn log_request(&self, tier: LocalApiAccessTier, operation: &str, response: &Response) {
        if operation == "ExportRedactedLog" {
            return;
        }
        let outcome = match response {
            Response::Error { code, .. } => format!("{code:?}"),
            _ => "ok".to_owned(),
        };
        // LocalApiRequest::Debug exposes only its static operation name.
        let line = format!("{tier:?} {operation} {outcome}\n");
        append_log(&self.log, line);
    }
}

fn append_log(log: &Mutex<VecDeque<String>>, line: String) {
    let mut log = log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if log.len() == 128 {
        log.pop_front();
    }
    log.push_back(line);
}

/// The host must unpublish before calling. Even an Err is a cleanup
/// failure after retirement: only a newly opened runtime may accept work.
pub(crate) async fn retire(client: &NativeClient) -> Result<(), ClientError> {
    let migration = client.migration.stop().await;
    let runtime = client.runtime();
    let retired = runtime.retire_for_migration().await;
    runtime.resources.endpoint().close().await;
    let pool = runtime.node.lock().await.store.pool.clone();
    crate::sqlite_shutdown::close(&pool).await;
    migration.and(retired)
}

#[cfg(unix)]
fn operator_uid(value: Option<&str>) -> Option<u32> {
    value.and_then(|uid| uid.parse().ok())
}

fn parse_operator(host: LocalApiHostMode, value: &str) -> ApiResult<String> {
    if cfg!(windows) || host == LocalApiHostMode::WindowsService {
        operator_sid(value).map_err(invalid)
    } else {
        value
            .parse::<u32>()
            .map(|uid| uid.to_string())
            .map_err(|_| invalid("operator must be a numeric UID"))
    }
}

fn set_identity(snapshot: &mut LocalApiStatusDto, identity: Identity) {
    snapshot.node_id = Some(identity.node_id);
    snapshot.network_id = Some(identity.network_id);
    snapshot.display_name = identity.display_name;
    snapshot.has_device_alias = identity.has_device_alias;
}

pub(crate) struct LocalApiInitialization {
    alias: Option<crate::native_client::DeviceAlias>,
    pub(crate) invitation: Option<crate::native_client::ClientInvitation>,
    guest: Option<crate::service_policy::GuestInvitation>,
}

impl LocalApiInitialization {
    pub(crate) fn parse(request: &Request) -> ApiResult<Self> {
        let (alias, invitation, guest) = match request {
            Request::Init { alias } => (commands::alias(alias)?, None, None),
            Request::Join {
                alias,
                credential,
                precode,
            } => {
                let credential = credential.as_str().trim().as_bytes();
                let guest = if !precode {
                    crate::service_policy::GuestInvitation::decode(credential).ok()
                } else {
                    None
                };
                let invitation = if guest.is_none() {
                    use crate::native_client::NativeInvitationExt as _;
                    let invitation = crate::client_invitation::ClientInvitation::decode(credential)
                        .map_err(|_| invalid("invalid invitation"))?;
                    if invitation
                        .code()
                        .map_err(|_| invalid("invalid precode"))?
                        .is_none()
                        && *precode
                    {
                        return Err(invalid("invitation does not match the selected join mode"));
                    }
                    Some(invitation)
                } else {
                    None
                };
                let alias = commands::alias(alias)?;
                if guest.is_some() && alias.is_some() {
                    return Err(invalid(
                        "the native guest join does not accept a device alias",
                    ));
                }
                (alias, invitation, guest)
            }
            _ => unreachable!("only Init or Join initializes a node"),
        };
        Ok(Self {
            alias,
            invitation,
            guest,
        })
    }

    pub(crate) async fn open(&self, dir: &Path) -> Result<NativeClient, ClientError> {
        if let Some(invitation) = &self.invitation {
            NativeClient::join_named(dir, invitation, BIND, self.alias.as_ref()).await
        } else if let Some(guest) = &self.guest {
            NativeClient::join_guest(dir, guest, BIND).await
        } else {
            NativeClient::create_named(dir, BIND, self.alias.as_ref()).await
        }
    }
}

fn pairing_started(pairing: &NativePairing) -> ApiResult {
    let text = pairing
        .information_snapshot()
        .and_then(|info| info.text())
        .map_err(|_| error(Code::Internal, "could not encode pairing information"))?;
    Ok(Response::PairingStarted {
        pairing_text: text.into(),
    })
}

pub(crate) async fn start_node_work(active: LocalApiLiveClient) {
    generation_work(active).await;
}

async fn generation_work(active: Active) {
    tokio::join!(drive_admission(&active), sync_member_services(&active));
}

async fn sync_member_services(Active { client, cancel, .. }: &Active) {
    use std::collections::{BTreeMap, BTreeSet};
    use tokio::time::Instant;

    // Notifications invalidate *all* prior successes. Failed or timed out
    // contacts stay on the short retry interval without driving healthy peers.
    const RETRY: Duration = Duration::from_secs(4);
    const RECONCILE: Duration = Duration::from_secs(30);
    let mut due = BTreeMap::new();
    let mut changes = client.state_changes();
    let mut expiry = None;
    loop {
        let status = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            status = client.status() => status,
        };

        let runtime = client.runtime();
        let notify = runtime.service_sync_notify();
        let mut wake = Instant::now() + RETRY;
        if status.member_ready() {
            let prepare = async {
                if runtime.files.has_external_backend()
                    && let Err(error) = runtime.policy.refresh_external_file_receiver().await
                {
                    tracing::warn!(%error, "could not publish live Files availability");
                }
                let peers = client.member_contact_peers().await;
                let node = runtime.node.lock().await;
                let services = runtime.services.lock().await;
                let now = crate::service_policy::now();
                let next = services
                    .access_shared(&node)
                    .ok()
                    .and_then(|access| access.ledger.next_guest_expiry(now));
                (peers, now, next)
            };
            let (mut peers, now, next) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                result = prepare => result,
            };
            if expiry != next {
                due.clear();
                expiry = next;
            }
            if let Some(deadline) = next {
                wake = wake.min(Instant::now() + Duration::from_secs((deadline - now).min(4)));
            }
            let admitted: BTreeSet<_> = peers.iter().copied().collect();
            due.retain(|peer, _| admitted.contains(peer));
            let start = Instant::now();
            peers.retain(|peer| due.get(peer).is_none_or(|deadline| *deadline <= start));
            let mut exchanges = JoinSet::new();
            let results = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = notify.notified() => None,
                _ = changes.changed() => None,
                result = sync_member_peers(&mut exchanges, peers, move |peer| {
                    let runtime = Arc::clone(&runtime);
                    async move {
                        runtime
                            .sync_full_services(iroh::EndpointAddr::new(peer), ContactClass::Background)
                            .await
                            .is_ok()
                    }
                }) => Some(result),
            };
            let Some(results) = results else {
                exchanges.shutdown().await;
                due.clear();
                continue;
            };
            for (peer, completed, success) in results {
                due.insert(peer, completed + if success { RECONCILE } else { RETRY });
            }
            if let Some(earliest) = due.values().min() {
                wake = wake.min(*earliest);
            }
        } else {
            due.clear();
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = notify.notified() => due.clear(),
            _ = changes.changed() => due.clear(),
            _ = tokio::time::sleep_until(wake) => {}
        }
    }
}

type SyncResult<P> = (P, tokio::time::Instant, bool);

async fn sync_member_peers<P, F>(
    exchanges: &mut JoinSet<SyncResult<P>>,
    peers: Vec<P>,
    mut sync_peer: impl FnMut(P) -> F,
) -> Vec<SyncResult<P>>
where
    P: Copy + Send + 'static,
    F: Future<Output = bool> + Send + 'static,
{
    let mut results = Vec::with_capacity(peers.len());
    let mut peers = peers.into_iter();
    loop {
        while exchanges.len() < MEMBER_SYNC_CONCURRENCY {
            let Some(peer) = peers.next() else {
                break;
            };
            // One budget for the full exchange, including prefix negotiation,
            // persistence of missing pages and the service tail.
            let exchange = tokio::time::timeout(MEMBER_SYNC_PEER_TIMEOUT, sync_peer(peer));
            exchanges.spawn(async move {
                let success = exchange.await.unwrap_or(false);
                (peer, tokio::time::Instant::now(), success)
            });
        }
        let Some(result) = exchanges.join_next().await else {
            return results;
        };
        // A failed worker leaves its peer due for the next sweep.
        if let Ok(result) = result {
            results.push(result);
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn member_sync_runs_later_peers_while_one_peer_is_stalled() {
    let (started, mut peers) = tokio::sync::mpsc::unbounded_channel();
    let stalled = Arc::new(tokio::sync::Notify::new());
    let healthy = Arc::new(tokio::sync::Semaphore::new(0));
    let pass = tokio::spawn({
        let stalled = stalled.clone();
        let healthy = healthy.clone();
        async move {
            let mut exchanges = JoinSet::new();
            sync_member_peers(&mut exchanges, (0usize..6).collect(), |peer| {
                let (started, stalled, healthy) =
                    (started.clone(), stalled.clone(), healthy.clone());
                async move {
                    started.send(peer).unwrap();
                    if peer == 0 {
                        stalled.notified().await;
                    } else {
                        healthy.acquire().await.unwrap().forget();
                    }
                    true
                }
            })
            .await;
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut initial = Vec::new();
        for _ in 0..MEMBER_SYNC_CONCURRENCY {
            initial.push(peers.recv().await.unwrap());
        }
        initial.sort_unstable();
        assert_eq!(initial, (0..MEMBER_SYNC_CONCURRENCY).collect::<Vec<_>>());
        assert!(
            peers.try_recv().is_err(),
            "the concurrency limit was exceeded"
        );
        healthy.add_permits(5);
        let mut later = [peers.recv().await.unwrap(), peers.recv().await.unwrap()];
        later.sort_unstable();
        assert_eq!(later, [4, 5]);
        stalled.notify_one();
        pass.await.unwrap();
    })
    .await
    .unwrap();
}

async fn drive_admission(active: &Active) {
    use miocube_core::membership_view::AdmissionWork;

    let Active { client, cancel, .. } = active;
    let mut changes = client.state_changes();
    let mut running = None;
    let mut contact = JoinSet::new();
    loop {
        changes.borrow_and_update();
        let read = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            state = client.membership_status() => state,
        };
        if let Ok((status, _, stage)) = read {
            let work = stage.admission_work(status.admission_attempt, running);
            if work != AdmissionWork::Unchanged {
                contact.shutdown().await;
                running = None;
                if let AdmissionWork::Contact(id) = work {
                    let client = client.clone();
                    running = Some(id);
                    contact.spawn(async move {
                        let _ = client.continue_admission_attempt(id).await;
                    });
                }
            }
            if stage == MembershipStage::Guest(GuestPhase::Pending) {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = client.redeem_guest() => {}
                }
            }
        }
        // Never retire the observer on rejection: a later explicit request
        // belongs to this same runtime. Only a completed contact backs off.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            changed = changes.changed() => if changed.is_err() { break },
            _ = contact.join_next(), if !contact.is_empty() => {
                running = None;
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    changed = changes.changed() => if changed.is_err() { break },
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(3)), if contact.is_empty() => {}
        }
    }
    contact.shutdown().await;
}

fn protocol(message: &str) -> IpcError {
    IpcError::ProtocolViolation(message.to_owned())
}

fn decode_envelope(payload: &Zeroizing<Vec<u8>>) -> Result<LocalApiEnvelope, IpcError> {
    // Decode directly from the wiping frame into the typed, wiping secrets.
    serde_json::from_slice(payload).map_err(|_| protocol("invalid LocalAPI request"))
}

fn connected_frame<T>(frame: Result<T, IpcError>) -> Result<Option<T>, IpcError> {
    match frame {
        Ok(frame) => Ok(Some(frame)),
        Err(IpcError::Io(err))
            if matches!(
                err.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) || is_clean_eof(&err) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

async fn respond<S: AsyncWrite + Unpin>(
    stream: &mut S,
    request_id: u64,
    result: Response,
) -> Result<(), IpcError> {
    let message = LocalApiServerMessage::Response { request_id, result };
    match write_json_frame_with_timeout(stream, &message, WRITE_TIMEOUT).await {
        Err(IpcError::FrameTooLarge { .. }) => {
            write_json_frame_with_timeout(
                stream,
                &LocalApiServerMessage::Response {
                    request_id,
                    result: error(
                        Code::InvalidArgument,
                        "response exceeds the LocalAPI frame limit",
                    )
                    .into(),
                },
                WRITE_TIMEOUT,
            )
            .await
        }
        result => result,
    }
}

async fn send_event<S: AsyncWrite + Unpin>(
    stream: &mut S,
    event: LocalApiEvent,
) -> Result<(), IpcError> {
    write_json_frame_with_timeout(
        stream,
        &LocalApiServerMessage::Event { event },
        WRITE_TIMEOUT,
    )
    .await
}

#[cfg(target_os = "linux")]
struct UnixCursor {
    generation: std::sync::Weak<crate::native_client::NativeClientRuntime>,
    tier: LocalApiAccessTier,
    revision: u64,
    files: u64,
}

#[cfg(target_os = "linux")]
enum UnixSection {
    Reply(Response),
    Membership(miocube_core::membership_view::HostMembership),
}

// Same-version UDS companion only. This distinct, strict read has no
// user-supplied commands, identities or privilege fields.
#[cfg(target_os = "linux")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum UnixRead {
    UnixSnapshot {
        wait_for_change: bool,
    },
    /// Read the ordinary invitation without issuing or saving a Precode.
    OrdinaryInvitation,
}

const SEQUENTIAL_REQUEST_ID: u64 = 1;

/// Exchanges one control request and its response on an already-connected
/// stream. Request IDs only need to be unique among in-flight requests; this
/// helper is sequential and does not deliver unsolicited events. After a
/// transport error or cancellation, discard the connection.
pub async fn connect_and_call<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    req: LocalApiRequest,
) -> Result<LocalApiResponse, IpcError> {
    let envelope = LocalApiEnvelope {
        request_id: SEQUENTIAL_REQUEST_ID,
        request: req,
    };
    write_json_frame_with_timeout(stream, &envelope, WRITE_TIMEOUT).await?;
    drop(envelope);
    read_response(stream).await
}

pub(crate) async fn read_response(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<LocalApiResponse, IpcError> {
    let mut reader = FrameReader::new();
    loop {
        let (kind, payload) = reader
            .read_zeroizing_frame_with_limit(stream, FrameLimit::MAX)
            .await?;
        if kind != FrameKind::ControlJson {
            return Err(IpcError::ProtocolViolation(
                "expected a LocalAPI JSON response".to_owned(),
            ));
        }
        match serde_json::from_slice::<LocalApiServerMessage>(&payload)
            .map_err(|_| protocol("invalid LocalAPI response"))?
        {
            LocalApiServerMessage::Response { request_id, result } => {
                if request_id != SEQUENTIAL_REQUEST_ID {
                    return Err(IpcError::ProtocolViolation(
                        "LocalAPI response request ID does not match".to_owned(),
                    ));
                }
                return Ok(result);
            }
            LocalApiServerMessage::Event { .. } => {}
        }
    }
}

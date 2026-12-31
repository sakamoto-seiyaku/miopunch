//! Controllable native client over the existing durable node and configured SDK.
//!
//! A host owns one client, calls operations, and awaits `close` before reopening
//! its directory. Invitations are capabilities: pass them through a trusted
//! channel and never include them in diagnostic output.
use std::{
    collections::BTreeMap,
    error::Error,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::{EndpointAddr, endpoint::Connection};
pub use miocube_core::membership_view::{
    ManualJoinPhase, MembershipStage, MembershipView, ViewScope,
};
use miocube_core::membership_view::{MembershipFacts, StageFacts};
use miocube_types::virtual_network::{
    SubnetAcceptMode, SubnetRouteViewDto, SubnetRuleDto, VirtualIpRuleDto,
    VirtualNetworkAclSnapshotDto, VirtualNetworkRuleEffect, VirtualNetworkSelectorDto,
    VirtualNetworkStatusDto,
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, Notify},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    admission_gate::{ADMISSION_REQUEST_ALPN, PRECODE_REQUEST_ALPN, ProtocolScope},
    admission_progress::{AdmissionAttempt, AdmissionHistoryEntry, ApplicationProgress},
    admission_rotation::{ADMISSION_ROTATION_ALPN, ROTATION_DELIVERY_ALPN, RotationProgress},
    connection_coordinator::ADMISSION_RECEIPT_ALPN,
    control_protocol::{AuthenticatedControl, ControlOwner, OwnedControl},
    file_transfer::{FileSource, FileTaskStatus, SendAttempt},
    invitation_pairing::{PairingDelivery, PairingInfo},
    manual_admission::{
        AdmissionRequest, AdmissionStage, ApprovalMode, ManualExchange, ManualInvitation,
    },
    native_admission_rotation::{self, RotationConfirmation},
    native_file_transfer::SendRecovery,
    native_member_links,
    native_member_services::{self, DatagramLease, MemberDatagramOwner, MemberService},
    native_migration::MigrationDriver,
    native_network::{NativeNetwork, NodeStatus},
    native_node_replacement::ReplacementQualification,
    native_services::PolicyCommits,
    node_control_backup::PendingAdmissionReceipt,
    precode::Precode,
    resources::{ContactClass, ResourceEndpoint},
    service_policy::LocalGuestStatus,
    state_observation::StateCursor,
    virtual_network::{SubnetOfferTarget, VirtualNetworkRuleTarget},
};

pub use crate::device_name::DeviceAlias;
pub use crate::native_clipboard::ClipboardCapabilityProbe;
pub use crate::native_file_transfer::{
    ExternalFileTransferBackend as FileTransferStorage, FileBackendCall, FileSelection,
    FileShareItem, FileShareItemOutcome, FileShareStatus, OwnedFileSelection, ReceiveBody,
    SendBody,
};
pub use crate::native_files::FileReceiveFolder;
pub use crate::{
    connection_coordinator::connection_diagnostic::LinkLog,
    native_link_throughput::{
        LinkThroughputFailure, LinkThroughputMode, LinkThroughputResult, LinkThroughputSample,
        LinkThroughputStopReason,
    },
    native_member_links::{
        MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks, MemberPathQuality, MemberPing,
        MemberPingFailure, MemberPingStage,
    },
    path_selection::MemberPathKind,
};
pub use iroh::{EndpointId, endpoint::MemberAcquisition};
pub use miocube_types::host_ipc::RecoveryExportOrigin;

pub type ClientError = Box<dyn Error + Send + Sync>;

/// Keep the reservation in the blocking closure: a dropped waiter cannot
/// release memory credit while Argon2 is still running.
pub(crate) static SECRET_WORKER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

pub(crate) async fn secret_job<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, ClientError> + Send + 'static,
) -> Result<T, ClientError> {
    let permit = SECRET_WORKER.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await?
}

/// Local consent for one Wi-Fi inventory. Never serialized or persisted.
#[cfg(any(target_os = "android", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WifiSelection(u64);

#[cfg(any(target_os = "android", test))]
impl WifiSelection {
    fn observe(before: u64, after: u64) -> Option<Self> {
        (before == after).then_some(Self(before))
    }

    /// Both offer operations capture the immutable pin on their first poll.
    /// Hold the policy commit's node lock across that poll only: even a
    /// synchronously completed probe cannot publish before the second check.
    async fn publish<T, N>(
        selection: Option<Self>,
        epoch: impl Fn() -> u64,
        node: &Mutex<N>,
        offer: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        use std::{future::poll_fn, task::Poll};
        let changed = "Wi-Fi 已变更，请刷新后重新确认网段。";
        let selected = selection.ok_or(changed)?;
        let guard = node.lock().await;
        if selected.0 != epoch() {
            return Err(changed.into());
        }
        let mut offer = std::pin::pin!(offer);
        let first = poll_fn(|cx| Poll::Ready(offer.as_mut().poll(cx))).await;
        if selected.0 != epoch() {
            return Err(changed.into());
        }
        drop(guard);
        match first {
            Poll::Ready(result) => result,
            Poll::Pending => offer.await,
        }
    }
}

pub(crate) use crate::member_service::MEMBER_MESSAGE;

pub(crate) fn allocate_service_handle(ids: &AtomicU64) -> Result<u64, ClientError> {
    ids.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| "native service identifier exhausted".into())
}

fn host_device_name() -> Option<String> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
    #[cfg(windows)]
    return std::env::var("COMPUTERNAME").ok();
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    {
        let output = std::process::Command::new("hostname").output().ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }
}

pub use crate::client_invitation::ClientInvitation;
pub use crate::native_migration::{NativeMigrationProgress, SourceExit};
pub(crate) trait NativeInvitationExt {
    fn material(&self) -> Result<ManualInvitation, ClientError>;
    fn code(&self) -> Result<Option<Precode>, ClientError>;
}

impl NativeInvitationExt for ClientInvitation {
    fn material(&self) -> Result<ManualInvitation, ClientError> {
        Ok(ManualInvitation::decode(&self.material_bytes()?)?)
    }
    fn code(&self) -> Result<Option<Precode>, ClientError> {
        self.precode_bytes()?
            .as_ref()
            .map(|bytes| Ok(Precode::decode(bytes)?))
            .transpose()
    }
}

/// Secret-free local state, obtained after verifying the durable SDK records.
pub struct ClientStatus {
    pub node: NodeStatus,
    pub display_name: Option<String>,
    pub has_device_alias: bool,
    pub member_display_names: BTreeMap<VerifyingKey, String>,
    pub admission: AdmissionStage,
    pub admission_attempt: Option<AdmissionAttempt>,
    /// Recorded recovery-card export progress. `None` means the record could not be read or verified.
    pub recovery_exported: Option<bool>,
    pub recovery_saved: bool,
    pub holds_genesis: bool,
    pub manual_rejected: bool,
    pub membership_ended: bool,
    pub replacement_ready: bool,
}

impl ClientStatus {
    pub fn manual_join_phase(&self) -> ManualJoinPhase {
        match self.admission {
            AdmissionStage::Complete => ManualJoinPhase::Complete,
            AdmissionStage::Approved | AdmissionStage::PendingMaterials => ManualJoinPhase::Joining,
            AdmissionStage::AwaitingApproval => {
                ManualJoinPhase::awaiting_delivery(self.admission_attempt)
            }
        }
    }

    pub fn stage_facts(&self, guest: Option<crate::service_policy::GuestPhase>) -> StageFacts {
        StageFacts {
            admission: self.manual_join_phase(),
            guest,
            membership_ended: self.membership_ended,
            holds_genesis: self.holds_genesis,
            recovery_saved: self.recovery_saved,
            replacement_pending: !self.replacement_ready,
            manual_rejected: self.manual_rejected,
        }
    }

    /// Background member work must also respect the runtime's card-save gate.
    pub fn member_ready(&self) -> bool {
        self.stage_facts(None).stage() == MembershipStage::Ready && self.recovery_saved
    }
}

/// Common read of the applied revision for the SDK ledger and host projections.
struct MembershipRead {
    status: ClientStatus,
    guest: Option<LocalGuestStatus>,
    view: MembershipView,
}

/// Only host metadata accompanies the scoped rows; the ledger and name
/// cache stay with the runtime.
pub struct NativeMembershipSnapshot {
    pub view: MembershipView,
    pub node_id: VerifyingKey,
    pub anchor: crate::management_auth::NetworkAnchor,
    pub display_name: Option<String>,
    pub has_device_alias: bool,
    pub holds_genesis: bool,
    pub recovery_exported: Option<bool>,
    pub(crate) directory: PathBuf,
}

/// The locally applied membership, this device's admission, and the provider
/// ledger read together. Use `cursor` to await another snapshot from this client.
pub struct ClientStateSnapshot {
    pub cursor: u64,
    pub status: ClientStatus,
    pub stage: MembershipStage,
    pub guest: Option<LocalGuestStatus>,
    pub pending_admissions: Vec<AdmissionRequest>,
    pub admission_display_names: BTreeMap<VerifyingKey, String>,
    pub admission_history: Vec<AdmissionHistoryEntry>,
    pub admission_rotation: Option<RotationProgress>,
    pub network_migration: Option<NativeMigrationProgress>,
    pub device_operations: Value,
}

/// A bounded native host. Incoming admission and member exchanges run while the
/// caller controls the client; there is no UI, alternate transport or SSH path.
pub struct NativeClient {
    pub(crate) notifications: Arc<crate::native_notifications::NativeNotifications>,
    pub(crate) host: Arc<RwLock<NativeHostCapabilities>>,
    pub(crate) migration: Arc<MigrationDriver>,
    #[cfg(not(target_os = "linux"))]
    file_receive_preference: PathBuf,
    _migration_cancel: tokio_util::sync::DropGuard,
}

/// The services bound to one native network.
pub(crate) struct NativeClientRuntime {
    pub(crate) policy: Arc<PolicyCommits>,
    pub(crate) service_handles: Arc<AtomicU64>,
    service_sync_notify: Arc<Notify>,
    auto_service_sync: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) link_probes: Arc<crate::native_link_throughput::Probes>,
    pub(crate) node: Arc<Mutex<NativeNetwork>>,
    pub(crate) resources: Arc<ResourceEndpoint>,
    pub(crate) files: Arc<crate::native_file_transfer::NativeFiles>,
    pub(crate) services: Arc<Mutex<crate::native_services::NativeServices>>,
    pub(crate) clipboard: Arc<crate::native_clipboard::NativeClipboard>,
    pub(crate) notifications: Arc<crate::native_notifications::NotificationRuntime>,
    pub(crate) forwarding: Arc<crate::native_forwarding::NativeForwarding>,
    pub(crate) web: Arc<crate::native_web::NativeWeb>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) web_proxy: Arc<crate::native_web_proxy::NativeWebProxy>,
    pub(crate) terminal: Arc<crate::native_terminal::NativeTerminal>,
    pub(crate) desktop_input: Arc<crate::native_desktop_input::NativeDesktopInput>,
    pub(crate) desktop_stream: Arc<crate::desktop_stream::Provider>,
    pub(crate) virtual_network: Arc<crate::virtual_network::NativeVirtualNetwork>,
    _virtual_network_owner: crate::virtual_network::VirtualNetworkOwner,
    _desktop_input_owner: crate::native_desktop_input::DesktopInputOwner,
    _terminal_owner: crate::native_terminal::TerminalOwner,
    #[cfg(not(target_arch = "wasm32"))]
    _web_proxy_owner: crate::native_web_proxy::WebProxyOwner,
    _web_owner: crate::native_web::WebOwner,
    _forwarding_owner: crate::native_forwarding::ForwardingOwner,
    _clipboard_owner: crate::native_clipboard::ClipboardOwner,
    _file_owner: crate::native_file_transfer::FileOwner,
    cancel: CancellationToken,
    _drop_cancel: tokio_util::sync::DropGuard,
    listener: Mutex<Option<JoinHandle<()>>>,
    pub(crate) removal_commits: tokio_util::task::TaskTracker,
    recovery_export_origin: RecoveryExportOrigin,
    recovery_saved: Arc<AtomicBool>,
    pub(crate) replacement_ready: Arc<AtomicBool>,
    pub(crate) replacement_qualification: Arc<ReplacementQualification>,
    admission_operation: Mutex<()>,
    pairing_deliveries: std::sync::Mutex<BTreeMap<EndpointId, Arc<PairingDelivery>>>,
    pub(crate) rotation_confirmation: Arc<RotationConfirmation>,
    pub(crate) network_policy: Arc<crate::native_network_policy::NetworkPolicyRuntime>,
}

/// Adapters supplied by the host, independent of the currently active private network.
#[derive(Clone, Default)]
pub struct NativeHostCapabilities {
    pub file_storage: Option<Arc<dyn FileTransferStorage>>,
    pub clipboard_probe: Option<ClipboardCapabilityProbe>,
    pub windows_service: bool,
}

impl NativeHostCapabilities {
    pub async fn create(
        self,
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
        config: crate::resources::ResourceConfig,
        alias: Option<&DeviceAlias>,
    ) -> Result<NativeClient, ClientError> {
        self.create_with_policy(path, bind, config, alias, None)
            .await
    }

    /// Atomically creates a new network and, when `initial_policy` is supplied,
    /// seals & persists revision 1 to SQLite BEFORE binding any socket so Day-0
    /// traffic strictly obeys the initial policy from the very first packet.
    pub async fn create_with_policy(
        self,
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
        config: crate::resources::ResourceConfig,
        alias: Option<&DeviceAlias>,
        initial_policy: Option<miocube_types::network_policy::NetworkAccessPolicy>,
    ) -> Result<NativeClient, ClientError> {
        if let Some(policy) = &initial_policy {
            policy
                .validate()
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()))?;
        }
        let node = NativeNetwork::create_configured(path.as_ref(), alias, config).await?;
        if let Some(policy) = initial_policy
            && let Err(err) =
                crate::native_network_policy::NetworkPolicyRuntime::seed_initial_policy(
                    &node, policy,
                )
                .await
        {
            node.close().await;
            return Err(err);
        }
        NativeClient::start_with_host(node, bind, self).await
    }

    pub async fn join(
        self,
        path: impl AsRef<Path>,
        invitation: &ClientInvitation,
        bind: Ipv4Addr,
        local: crate::resources::ResourceConfig,
        alias: Option<&DeviceAlias>,
    ) -> Result<NativeClient, ClientError> {
        let config = crate::client_contact::import_contact(local, invitation.bootstrap())?;
        let node = NativeNetwork::join_from_pairing(
            path,
            invitation,
            &p2panda_core::SigningKey::generate(),
            &config,
            alias,
        )
        .await?;
        NativeClient::start_with_host(node, bind, self).await
    }

    pub(crate) async fn join_guest(
        self,
        path: &Path,
        invitation: &crate::service_policy::GuestInvitation,
        bind: Ipv4Addr,
    ) -> Result<NativeClient, ClientError> {
        let ordinary = invitation.ordinary_contact()?;
        let config =
            crate::client_contact::import_contact(Default::default(), ordinary.bootstrap())?;
        let node = NativeNetwork::join_guest_configured(
            path,
            ordinary.material()?,
            config,
            invitation.encode()?,
        )
        .await?;
        NativeClient::start_with_host(node, bind, self).await
    }

    pub async fn open(
        self,
        dir: impl AsRef<Path>,
        bind: Ipv4Addr,
    ) -> Result<NativeClient, ClientError> {
        let path = dir.as_ref();
        if let Some(invitation) = crate::network_migration::client_invitation(path)? {
            let client = MigrationDriver::reopen(path, bind, invitation, self).await?;
            #[cfg(not(target_os = "linux"))]
            let client = NativeClient {
                file_receive_preference: file_receive_preference(path),
                ..client
            };
            return Ok(client);
        }
        NativeClient::start_with_host(NativeNetwork::open(path).await?, bind, self).await
    }
}

impl NativeClient {
    pub async fn create(path: impl AsRef<Path>, bind: Ipv4Addr) -> Result<Self, ClientError> {
        Self::create_with_resources(path, bind, Default::default()).await
    }
    pub async fn create_with_resources(
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
        config: crate::resources::ResourceConfig,
    ) -> Result<Self, ClientError> {
        NativeHostCapabilities::default()
            .create(path, bind, config, None)
            .await
    }

    pub async fn create_named(
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
        alias: Option<&DeviceAlias>,
    ) -> Result<Self, ClientError> {
        NativeHostCapabilities::default()
            .create(path, bind, Default::default(), alias)
            .await
    }

    pub async fn create_named_with_policy(
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
        alias: Option<&DeviceAlias>,
        initial_policy: Option<miocube_types::network_policy::NetworkAccessPolicy>,
    ) -> Result<Self, ClientError> {
        NativeHostCapabilities::default()
            .create_with_policy(path, bind, Default::default(), alias, initial_policy)
            .await
    }

    /// Reopen incomplete admission with a new complete precode invitation.
    /// Contact resources are imported before binding, preserving local policy.
    pub async fn resume(
        path: impl AsRef<Path>,
        invitation: &ClientInvitation,
        bind: Ipv4Addr,
    ) -> Result<Self, ClientError> {
        let mut node = NativeNetwork::open(path).await?;
        let code = invitation
            .code()?
            .ok_or("continuation requires a precode")?;
        NativeClientRuntime::remember_existing_admission(&node).await?;
        let config = crate::client_contact::import_contact(
            node.resource_configuration()?,
            invitation.bootstrap(),
        )?;
        NativeClientRuntime::select_precode(&mut node, &code, invitation, Some(&config)).await?;
        Self::start(node, bind).await
    }
    pub async fn join(
        path: impl AsRef<Path>,
        invitation: &ClientInvitation,
        bind: Ipv4Addr,
    ) -> Result<Self, ClientError> {
        Self::join_with_resources(path, invitation, bind, Default::default()).await
    }
    pub async fn join_with_resources(
        path: impl AsRef<Path>,
        invitation: &ClientInvitation,
        bind: Ipv4Addr,
        local: crate::resources::ResourceConfig,
    ) -> Result<Self, ClientError> {
        NativeHostCapabilities::default()
            .join(path, invitation, bind, local, None)
            .await
    }

    pub async fn join_named(
        path: impl AsRef<Path>,
        invitation: &ClientInvitation,
        bind: Ipv4Addr,
        alias: Option<&DeviceAlias>,
    ) -> Result<Self, ClientError> {
        NativeHostCapabilities::default()
            .join(path, invitation, bind, Default::default(), alias)
            .await
    }

    pub async fn open(dir: impl AsRef<Path>, bind_ip: Ipv4Addr) -> Result<Self, ClientError> {
        NativeHostCapabilities::default().open(dir, bind_ip).await
    }

    pub async fn open_with_service_mode(
        dir: impl AsRef<Path>,
        bind_ip: Ipv4Addr,
        service_mode: bool,
    ) -> Result<Self, ClientError> {
        NativeHostCapabilities {
            windows_service: service_mode,
            ..Default::default()
        }
        .open(dir, bind_ip)
        .await
    }

    /// Reopen a fixture with its TCP listener but without in-band direct offers.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_open_without_member_direct_announcements(
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
    ) -> Result<Self, ClientError> {
        let mut node = NativeNetwork::open(path).await?;
        node.test_suppress_member_direct_announcements();
        Self::start(node, bind).await
    }

    pub(crate) async fn start(node: NativeNetwork, bind: Ipv4Addr) -> Result<Self, ClientError> {
        Self::start_with_host(node, bind, NativeHostCapabilities::default()).await
    }

    pub(crate) async fn start_with_host(
        node: NativeNetwork,
        bind: Ipv4Addr,
        host: NativeHostCapabilities,
    ) -> Result<Self, ClientError> {
        let changes = node.store.changes.clone();
        #[cfg(not(target_os = "linux"))]
        let file_receive_preference = file_receive_preference(&node.directory);
        let runtime = NativeClientRuntime::start(
            Arc::new(Mutex::new(node)),
            bind,
            Arc::new(AtomicU64::new(1)),
            &host,
        )
        .await?;
        let migration = Arc::new(MigrationDriver::new(changes, bind, runtime));
        let migration_cancel = migration.cancel.clone().drop_guard();
        Ok(Self {
            notifications: crate::native_notifications::NativeNotifications::new(&migration),
            host: Arc::new(RwLock::new(host)),
            migration,
            #[cfg(not(target_os = "linux"))]
            file_receive_preference,
            _migration_cancel: migration_cancel,
        })
    }

    /// The caller holds the transition lock while adopting an already-open client.
    pub(crate) fn attach_companion(
        &self,
        storage: Arc<dyn FileTransferStorage>,
        probe: ClipboardCapabilityProbe,
    ) {
        let mut host = self.host.write().expect("native host capabilities");
        let runtime = self.runtime();
        runtime.files.set_external_backend(storage.clone());
        runtime
            .clipboard
            .set_clipboard_capability_probe(probe.clone());
        runtime.virtual_network.set_service_mode(true);
        *host = NativeHostCapabilities {
            file_storage: Some(storage),
            clipboard_probe: Some(probe),
            windows_service: true,
        };
    }

    pub(crate) fn runtime(&self) -> Arc<NativeClientRuntime> {
        self.migration.completed_runtime()
    }

    pub(crate) fn notify_service_sync(&self) {
        self.runtime().notify_service_sync();
    }

    pub(crate) async fn member_contact_peers(&self) -> Vec<EndpointId> {
        self.runtime()
            .node
            .lock()
            .await
            .admission_gate()
            .member_contact_peers()
    }

    pub async fn state_snapshot(&self) -> Result<ClientStateSnapshot, ClientError> {
        let _transition = self.migration.transition.lock().await;
        let runtime = self.runtime();
        loop {
            let mut snapshot = runtime.runtime_snapshot().await?;
            snapshot.network_migration = self.migration.progress();
            if snapshot.cursor == self.migration.changes.cursor() {
                return Ok(snapshot);
            }
        }
    }

    /// Read the local role and admission together, without loading the provider ledger.
    pub(crate) async fn membership_status(
        &self,
    ) -> Result<(ClientStatus, Option<LocalGuestStatus>, MembershipStage), ClientError> {
        let _transition = self.migration.transition.lock().await;
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let read = runtime.read_membership(&node, ViewScope::Members).await?;
        Ok((read.status, read.guest, read.view.stage))
    }

    /// Inspect a saved node directory offline without starting networking,
    /// reporting `MembershipStage::Removed` when this device has already left
    /// or been removed from its previous network.
    pub async fn inspect_saved_stage(
        dir: impl AsRef<Path>,
    ) -> Result<miocube_core::membership_view::MembershipStage, ClientError> {
        let node = NativeNetwork::open(dir).await?;
        let ended = node.membership_ended();
        node.close().await;
        if ended {
            Ok(miocube_core::membership_view::MembershipStage::Removed)
        } else {
            Ok(miocube_core::membership_view::MembershipStage::Ready)
        }
    }

    /// Observe the installed node without advancing admission or mounting host services.
    pub async fn membership_view(
        &self,
        scope: ViewScope,
    ) -> Result<NativeMembershipSnapshot, ClientError> {
        let _transition = self.migration.transition.lock().await;
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let MembershipRead { status, view, .. } = runtime.read_membership(&node, scope).await?;
        Ok(NativeMembershipSnapshot {
            view,
            node_id: status.node.node_id,
            anchor: status.node.anchor,
            display_name: status.display_name,
            has_device_alias: status.has_device_alias,
            holds_genesis: status.holds_genesis,
            recovery_exported: status.recovery_exported,
            directory: node.directory.clone(),
        })
    }

    pub(crate) fn state_changes(&self) -> tokio::sync::watch::Receiver<StateCursor> {
        self.migration.changes.subscribe()
    }

    /// Wait without polling across changes to either active network or migration.
    pub async fn observe_state(&self, after: u64) -> Result<ClientStateSnapshot, ClientError> {
        let mut updates = self.state_changes();
        tokio::select! {
            biased;
            _ = self.migration.cancel.cancelled() => return Err("client closed".into()),
            changed = updates.wait_for(|cursor| cursor.revision != after) => { changed?; }
        }
        self.state_snapshot().await
    }

    pub async fn close(self) -> Result<(), ClientError> {
        #[cfg(not(target_arch = "wasm32"))]
        self.runtime().web_proxy.close_all().await;
        self.runtime().desktop_input.close().await;
        self.migration.stop().await?;
        let migration =
            Arc::try_unwrap(self.migration).map_err(|_| "client migration still owned")?;
        Arc::try_unwrap(migration.into_runtime())
            .map_err(|_| "client runtime still owned")?
            .close()
            .await
    }
}

pub(crate) struct AutoServiceSyncGuard(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for AutoServiceSyncGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl NativeClientRuntime {
    pub(crate) fn notify_service_sync(&self) {
        self.service_sync_notify.notify_one();
    }

    pub(crate) fn attach_auto_service_sync(&self) -> AutoServiceSyncGuard {
        if self.auto_service_sync.fetch_add(1, Ordering::AcqRel) == 0 {
            self.service_sync_notify.notify_one();
        }
        AutoServiceSyncGuard(Arc::clone(&self.auto_service_sync))
    }

    pub(crate) async fn start(
        shared_node: Arc<Mutex<NativeNetwork>>,
        bind: Ipv4Addr,
        service_handles: Arc<AtomicU64>,
        host: &NativeHostCapabilities,
    ) -> Result<Self, ClientError> {
        Self::start_with_bind_handoff(shared_node, bind, service_handles, host, async { Ok(()) })
            .await
    }

    pub(crate) async fn start_with_bind_handoff(
        shared_node: Arc<Mutex<NativeNetwork>>,
        bind: Ipv4Addr,
        service_handles: Arc<AtomicU64>,
        host: &NativeHostCapabilities,
        before_bind: impl Future<Output = Result<(), ClientError>>,
    ) -> Result<Self, ClientError> {
        let mut node = shared_node.lock().await;
        crate::native_device_management::recover_saved_departure(&mut node).await?;
        node.refresh_system_device_name(host_device_name().as_deref())?;
        Self::remember_existing_admission(&node).await?;
        let recovery_saved = Arc::new(AtomicBool::new(
            recovery_state(&node)?.is_none_or(|state| state.saved),
        ));
        let replacement_ready = Arc::new(AtomicBool::new(
            crate::native_node_replacement::prepare_for_open(&node).await?,
        ));
        node.admission_gate()
            .register_protocol(MEMBER_MESSAGE, ProtocolScope::Member);
        node.admission_gate()
            .register_protocol(ADMISSION_RECEIPT_ALPN, ProtocolScope::AdmissionRequest);
        node.admission_gate()
            .register_protocol(crate::web::WEB_ALPN, ProtocolScope::Member);
        node.admission_gate()
            .register_protocol(crate::terminal::TERMINAL_ALPN, ProtocolScope::Member);
        for protocol in [
            crate::forwarding::Protocol::Tcp,
            crate::forwarding::Protocol::Udp,
        ] {
            node.admission_gate()
                .register_protocol(protocol.alpn(), ProtocolScope::Member);
        }
        for alpn in crate::clipboard::CLIPBOARD_ALPNS {
            node.admission_gate()
                .register_protocol(alpn, ProtocolScope::Member);
        }
        node.admission_gate()
            .register_protocol(crate::file_transfer::FILE_ALPN, ProtocolScope::Member);
        node.admission_gate()
            .register_protocol(crate::policy_rescue::POLICY_SYNC_ALPN, ProtocolScope::Bootstrap);
        node.admission_gate()
            .register_protocol(crate::service_policy::POLICY_ALPN, ProtocolScope::Member);
        node.admission_gate()
            .register_protocol(crate::device_operation::DEVICE_ALPN, ProtocolScope::Member);
        node.admission_gate().register_protocol(
            crate::credential_custody::CUSTODY_ALPN,
            ProtocolScope::Member,
        );
        node.admission_gate().register_protocol(
            crate::device_operation::DEVICE_RESULT_ALPN,
            ProtocolScope::AdmissionRequest,
        );
        node.admission_gate().register_protocol(
            crate::device_protocol::DEPARTURE_ALPN,
            ProtocolScope::AdmissionRequest,
        );
        node.admission_gate().register_protocol(
            crate::device_protocol::REMOVAL_ALPN,
            ProtocolScope::AdmissionRequest,
        );
        node.admission_gate().register_protocol(
            crate::service_policy::GUEST_ALPN,
            ProtocolScope::AdmissionRequest,
        );
        // Dial-only pre-admission invitation delivery. This ALPN is not in
        // this network host's advertised incoming protocol set.
        node.admission_gate().register_protocol(
            crate::invitation_pairing::PAIRING_ALPN,
            ProtocolScope::AdmissionRequest,
        );
        let base_resources_config = node.resource_configuration()?;
        let (network_policy, projected_network) =
            crate::native_network_policy::NetworkPolicyRuntime::load_for_startup(
                &node,
                &base_resources_config,
            )
            .await?;
        let resources_config = projected_network.resource_config;
        let initial_preferred_peers = projected_network.preferred_peers;
        ResourceEndpoint::validate_contact_timeout(Duration::from_millis(
            resources_config.maintenance.contact_timeout_ms,
        ))?;
        let forwarding = crate::native_forwarding::NativeForwarding::new(
            node.admission_gate().clone(),
            resources_config.business_channel.clone(),
            service_handles.clone(),
        )?;
        crate::native_custody::validate(&node)?;
        let mut services = crate::native_services::NativeServices::load(&node).await?;
        let guest = services
            .guest
            .as_ref()
            .map(crate::service_policy::GuestInvitation::id);
        let files = Arc::new(crate::native_file_transfer::NativeFiles::open_with_backend(
            node.admission_gate().clone(),
            forwarding.channel_budget.clone(),
            &node.directory,
            guest,
            host.file_storage.clone(),
        )?);
        #[cfg(target_os = "linux")]
        services.restore_linux_receiver(&node, &files).await?;
        let desktop_input = crate::native_desktop_input::NativeDesktopInput::open_with_switch(
            node.directory.join("desktop-input.json"),
            services.loaded_desktop_input_switch(),
        )?;
        let desktop_stream = Arc::new(crate::desktop_stream::Provider::default());
        let clipboard = crate::native_clipboard::NativeClipboard::new(
            node.admission_gate().clone(),
            node.node_key.verifying_key(),
            files.clone(),
            forwarding.channel_budget.clone(),
            host.clipboard_probe.clone(),
        );
        services
            .declare_on_start(
                &node,
                &files,
                desktop_input.capability(),
                clipboard.idle_capability().await.read,
            )
            .await?;
        let access = services.access_shared(&node)?;
        let service_sync_notify = Arc::new(Notify::new());
        let auto_service_sync = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notifications = crate::native_notifications::NotificationRuntime::new(
            node.anchor.into(),
            access.clone(),
            services.loaded_notification_switch(),
            forwarding.channel_budget.clone(),
            service_sync_notify.clone(),
        );
        let web = crate::native_web::NativeWeb::new(
            node.admission_gate().clone(),
            service_handles.clone(),
        );
        #[cfg(not(target_arch = "wasm32"))]
        let web_proxy = crate::native_web_proxy::NativeWebProxy::new();
        #[cfg(not(target_arch = "wasm32"))]
        web.attach_proxy(Arc::downgrade(&web_proxy));
        let terminal = crate::native_terminal::NativeTerminal::new(
            node.admission_gate().clone(),
            forwarding.channel_budget.clone(),
            service_handles.clone(),
        );
        let virtual_network = crate::virtual_network::NativeVirtualNetwork::open_with_settings(
            &node,
            access.clone(),
            services.guest.is_some(),
            host.windows_service,
            services.loaded_virtual_network_settings(),
        )?;
        let virtual_network_owner =
            crate::virtual_network::VirtualNetworkOwner(virtual_network.clone());
        node.naming_listener = Arc::downgrade(&virtual_network);
        services.attach_virtual_network(node.naming_listener.clone());
        services.attach_runtimes(
            &node,
            &files,
            &clipboard,
            &notifications,
            &forwarding,
            &web,
            &terminal,
            &desktop_input,
            &desktop_stream,
            access,
        );
        services.set_service_sync_notify(Arc::clone(&service_sync_notify));
        #[cfg(target_os = "linux")]
        let receive_preference = services.loaded_linux_receive_preference();
        let services = Arc::new(Mutex::new(services));
        {
            let saved_subprefs = network_policy.persisted_daily_subprefs();
            clipboard.set_allow_images(saved_subprefs.clipboard_allow_images);
            notifications.set_sound_enabled(saved_subprefs.notification_sound_enabled);
            desktop_input.set_sync_lock_screen(saved_subprefs.desktop_input_sync_lock_screen);
        }
        node.network_policy_listener = Arc::downgrade(&network_policy);
        before_bind.await?;
        // Keep the transport bind future out of the caller's startup stack.
        let resources =
            Arc::new(Box::pin(node.bind_application_with_config(bind, resources_config)).await?);
        resources.endpoint().set_physical_egress_preferred(
            network_policy
                .local_network_prefs()
                .egress_mode
                .prefers_physical_uplink(),
        );
        if let Some(provider) = &resources.member_relay
            && !initial_preferred_peers.is_empty()
        {
            provider
                .transport
                .set_preferred_peers(initial_preferred_peers);
        }
        network_policy
            .reconcile_side_channel_listener(&node, &resources)
            .await;
        let (fusion, gate) = resources
            .member_fusion
            .as_ref()
            .expect("native client member owner")
            .clone();
        resources.install_member_repair();
        let policy = PolicyCommits::new(&shared_node, &services, &files);
        #[cfg(target_os = "linux")]
        let policy = policy.with_linux_receive_preference(receive_preference);
        let policy = Arc::new(policy);
        notifications.start(&resources);
        virtual_network.attach_control(&policy, &resources);
        // Android publishes the matching host through android_vpn_host_ready.
        #[cfg(not(target_os = "android"))]
        virtual_network.start();
        resources.endpoint().set_alpns(
            vec![
                ADMISSION_REQUEST_ALPN.to_vec(),
                PRECODE_REQUEST_ALPN.to_vec(),
                ADMISSION_RECEIPT_ALPN.to_vec(),
                ADMISSION_ROTATION_ALPN.to_vec(),
                ROTATION_DELIVERY_ALPN.to_vec(),
                crate::policy_rescue::POLICY_RESCUE_ALPN.to_vec(),
                crate::policy_rescue::POLICY_SYNC_ALPN.to_vec(),
                MEMBER_MESSAGE.to_vec(),
                crate::connection_coordinator::MEMBER_ALPN.to_vec(),
                #[cfg(feature = "rtc-probe")]
                crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN.to_vec(),
                crate::native_network::FUSED_MEMBER_ALPN.to_vec(),
                crate::connection_recovery::CONNECTION_RECOVERY_ALPN.to_vec(),
                crate::web::WEB_ALPN.to_vec(),
                crate::terminal::TERMINAL_ALPN.to_vec(),
                crate::forwarding::TCP_ALPN.to_vec(),
                crate::forwarding::UDP_ALPN.to_vec(),
                crate::file_transfer::FILE_ALPN.to_vec(),
                crate::service_policy::POLICY_ALPN.to_vec(),
                crate::device_operation::DEVICE_ALPN.to_vec(),
                crate::credential_custody::CUSTODY_ALPN.to_vec(),
                crate::device_operation::DEVICE_RESULT_ALPN.to_vec(),
                crate::device_protocol::DEPARTURE_ALPN.to_vec(),
                crate::device_protocol::REMOVAL_ALPN.to_vec(),
                crate::management_recovery::MANAGEMENT_RECOVERY_ALPN.to_vec(),
                crate::service_policy::GUEST_ALPN.to_vec(),
            ]
            .into_iter()
            .chain(crate::clipboard::CLIPBOARD_ALPNS.map(<[u8]>::to_vec))
            .collect(),
        );
        drop(node);
        let node = shared_node;
        let cancel = CancellationToken::new();
        let rotation_confirmation = Arc::new(RotationConfirmation::default());
        let removal_commits = tokio_util::task::TaskTracker::new();
        {
            let fanout_node = node.clone();
            let fanout_resources = Arc::downgrade(&resources);
            let fanout_policy = network_policy.clone();
            let fanout_tracker = removal_commits.clone();
            let fanout_cancel = cancel.clone();
            network_policy.set_resealed_broadcast_hook(Arc::new(move |signed| {
                let Some(resources) = fanout_resources.upgrade() else {
                    return;
                };
                let node = fanout_node.clone();
                let net_policy = fanout_policy.clone();
                let tracker = fanout_tracker.clone();
                let inner_tracker = tracker.clone();
                let cancel = fanout_cancel.clone();
                tracker.spawn(async move {
                    let gate = node.lock().await.admission_gate().clone();
                    if let Some((_, peers)) = gate.member_contact_snapshot(None) {
                        for peer in peers {
                            let node = node.clone();
                            let resources = resources.clone();
                            let net_policy = net_policy.clone();
                            let offered = signed.clone();
                            let cancel = cancel.clone();
                            inner_tracker.spawn(async move {
                                tokio::select! {
                                    _ = cancel.cancelled() => {},
                                    _ = crate::native_network_policy::sync_policy_with_peer(
                                        peer,
                                        &node,
                                        &resources,
                                        &net_policy,
                                        Some(offered),
                                        crate::resources::ContactClass::Foreground,
                                    ) => {},
                                }
                            });
                        }
                    }
                });
            }));
        }
        let replacement_qualification = Arc::new(ReplacementQualification {
            node: node.clone(),
            services: services.clone(),
            policy: policy.clone(),
            resources: resources.clone(),
            removal_commits: removal_commits.clone(),
            ready: replacement_ready.clone(),
            recovery_saved: recovery_saved.clone(),
            operation: Mutex::new(()),
        });
        let link_probes = Arc::new(crate::native_link_throughput::Probes::new(
            forwarding.channel_budget.clone(),
        ));
        let listener = {
            let policy = policy.clone();
            let network_policy_for_listener = network_policy.clone();
            let endpoint = resources.endpoint().clone();
            let resources = resources.clone();
            let node = node.clone();
            let cancel = cancel.clone();
            let removal_commits = removal_commits.clone();
            let recovery_saved = recovery_saved.clone();
            let replacement_ready = replacement_ready.clone();
            let replacement_qualification = replacement_qualification.clone();
            let rotation_confirmation = rotation_confirmation.clone();
            let files = files.clone();
            let services = services.clone();
            let clipboard = clipboard.clone();
            let forwarding = forwarding.clone();
            let web = web.clone();
            let terminal = terminal.clone();
            let member_contacts = resources.member_contacts.clone();
            let members = native_member_services::MemberServices {
                terminal: terminal.clone(),
                files: files.clone(),
                forwarding: forwarding.clone(),
                web: web.clone(),
                clipboard: clipboard.clone(),
                notifications: notifications.clone(),
                node: node.clone(),
                policies: services.clone(),
                desktop_input: desktop_input.clone(),
                desktop_stream: desktop_stream.clone(),
                virtual_network: virtual_network.clone(),
                link_probes: link_probes.clone(),
                resources: resources.clone(),
                member_contacts: member_contacts.clone(),
                member_relay: resources
                    .member_relay
                    .as_ref()
                    .expect("native member relay")
                    .clone(),
                relay_budget: Duration::from_millis(
                    resources.maintenance_policy().contact_timeout_ms,
                ),
            };
            let member_sessions = MemberSessionRegistry::new(cancel.clone());
            {
                let member_sessions = member_sessions.clone();
                let members = members.clone();
                let resources_for_mount = resources.clone();
                resources.install_member_session_handler(move |connection| {
                    if let Some(lease) = mount_member_session(
                        &member_sessions,
                        &members,
                        &resources_for_mount,
                        connection,
                    ) {
                        native_member_services::hand_off_datagrams(connection.stable_id(), lease);
                    }
                });
            }
            let service_sync_notify_for_listener = Arc::clone(&service_sync_notify);
            let auto_service_sync_for_listener = Arc::clone(&auto_service_sync);
            tokio::spawn(async move {
                let mut handlers = tokio::task::JoinSet::new();
                let mut background = tokio::task::JoinSet::new();
                if !replacement_ready.load(Ordering::Acquire) {
                    background.spawn(replacement_qualification.run());
                }
                background.spawn(admission_receipts(
                    node.clone(),
                    resources.clone(),
                    recovery_saved.clone(),
                    replacement_ready.clone(),
                ));
                background.spawn(native_admission_rotation::maintain(
                    node.clone(),
                    resources.clone(),
                    recovery_saved.clone(),
                    replacement_ready.clone(),
                ));
                background.spawn(native_admission_rotation::commit_when_ready(
                    node.clone(),
                    resources.clone(),
                    rotation_confirmation,
                ));
                background.spawn(sync_member_management(
                    members.clone(),
                    policy.clone(),
                    resources.clone(),
                    gate.clone(),
                    recovery_saved.clone(),
                    replacement_ready.clone(),
                    removal_commits.clone(),
                    network_policy_for_listener.clone(),
                    Arc::clone(&service_sync_notify_for_listener),
                    Arc::clone(&auto_service_sync_for_listener),
                ));
                background.spawn(sync_virtual_network_edits(
                    members.clone(),
                    policy.clone(),
                    removal_commits.clone(),
                ));
                // Disk maintenance and access publication can wait for other node operations.
                // Keep that work off the accept loop, with at most one refresh in flight.
                {
                    let node = node.clone();
                    let policy = policy.clone();
                    let files = files.clone();
                    let expiry_sync_notify = Arc::clone(&service_sync_notify_for_listener);
                    background.spawn(async move {
                        let mut changes = node.lock().await.store.changes.subscribe();
                        loop {
                            if let Err(error) = policy.refresh_if_due().await {
                                tracing::warn!(%error, "could not refresh service access");
                                files.enforce_access();
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                continue;
                            }
                            tokio::select! {
                                _ = policy.wait_for_expiry() => {
                                    expiry_sync_notify.notify_one();
                                },
                                changed = changes.changed() => if changed.is_err() { break },
                            }
                        }
                    });
                }
                if let Some(contacts) = member_contacts.clone() {
                    background.spawn(async move {
                        loop {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            if let Err(error) = contacts.refresh_async().await {
                                tracing::warn!(%error, "could not save verified member paths");
                            }
                        }
                    });
                }
                {
                    let files = files.clone();
                    background.spawn(async move {
                        loop {
                            files.wait_for_partial_expiry().await;
                            files.expire_partials().await;
                        }
                    });
                }
                {
                    let files = files.clone();
                    let resources = resources.clone();
                    background.spawn(async move {
                        loop {
                            files.wait_for_reconciliation().await;
                            files.reconcile_receives(&resources).await;
                        }
                    });
                }
                // Watch relay/network transitions + periodic check so
                // `pause_member_relay_on_metered` dynamically reacts when
                // switching between Wi-Fi and cellular/metered links.
                {
                    let node = node.clone();
                    let resources = resources.clone();
                    let net_policy = network_policy_for_listener.clone();
                    let cancel = cancel.clone();
                    background.spawn(async move {
                        use n0_watcher::Watcher as _;
                        let mut relay_stream = resources.endpoint().home_relay_status().stream();
                        let mut interval = tokio::time::interval(Duration::from_secs(15));
                        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        let mut last_net_gen = resources.endpoint().udp_network_generation();
                        let mut last_policy_rev: Option<u64> = None;
                        let mut last_h3_observe_at: Option<tokio::time::Instant> = None;
                        const H3_OBSERVE_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
                        loop {
                            tokio::select! {
                                _ = cancel.cancelled() => break,
                                _ = interval.tick() => {}
                                _ = resources.endpoint().wait_network_generation_change(&last_net_gen) => {}
                                next = futures_util::StreamExt::next(&mut relay_stream) => {
                                    if next.is_none() {
                                        break;
                                    }
                                }
                            }
                            let should_observe_h3 = {
                                let guard = node.lock().await;
                                let _ = net_policy
                                    .refresh_metered_forwarding(&guard, &resources)
                                    .await;
                                net_policy
                                    .should_run_background_https_observation(&guard, &resources)
                                    .await
                            };
                            if !should_observe_h3 {
                                if !last_net_gen.is_current() {
                                    last_net_gen = resources.endpoint().udp_network_generation();
                                }
                                continue;
                            }
                            let policy_rev = net_policy.current_revision().await;
                            let now = tokio::time::Instant::now();
                            let network_changed = !last_net_gen.is_current();
                            let policy_changed = last_policy_rev != Some(policy_rev);
                            let refresh_due = last_h3_observe_at.is_none_or(|at| {
                                now.saturating_duration_since(at) >= H3_OBSERVE_REFRESH_INTERVAL
                            });
                            if network_changed || policy_changed || refresh_due {
                                last_net_gen = resources.endpoint().udp_network_generation();
                                last_policy_rev = Some(policy_rev);
                                last_h3_observe_at = Some(now);
                                tokio::select! {
                                    _ = cancel.cancelled() => break,
                                    _ = net_policy.refresh_main_socket_https_observation(resources.endpoint()) => {}
                                }
                            }
                        }
                    });
                }
                let mut standby = crate::member_standby::MemberStandby::new(&resources);
                let mut eligibility = node.lock().await.store.changes.subscribe();
                let mut background_wake = resources.subscribe_background_wake();
                let mut net_gen = endpoint.udp_network_generation();
                let mut physical_uplink = physical_uplink_fingerprint(&endpoint.addr());
                loop {
                    let next = standby.next_due().filter(|_| {
                        recovery_saved.load(Ordering::Acquire)
                            && replacement_ready.load(Ordering::Acquire)
                    });
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = standby.completed(), if standby.len() > 0 => {},
                        Some(Ok(connection)) = fusion.accept() => {
                            mount_member_session(&member_sessions, &members, &resources, &connection);
                        }
                        _ = endpoint.wait_network_generation_change(&net_gen) => {
                            net_gen = endpoint.udp_network_generation();
                            let current_uplink = physical_uplink_fingerprint(&endpoint.addr());
                            let changed =
                                physical_uplink_changed(&physical_uplink, &current_uplink);
                            physical_uplink = current_uplink;
                            if changed {
                                resources.wake_all_background_backoff();
                                standby.sync_wake_generation(&resources);
                            }
                        }
                        changed = background_wake.changed() => {
                            if changed.is_ok() {
                                standby.sync_wake_generation(&resources);
                            }
                        }
                        changed = eligibility.changed() => {
                            if changed.is_err() { break; }
                            standby.eligibility_changed();
                        }
                        _ = tokio::time::sleep_until(next.unwrap_or_else(tokio::time::Instant::now)), if next.is_some() => {
                            if recovery_saved.load(Ordering::Acquire) && replacement_ready.load(Ordering::Acquire) {
                                standby.schedule(&resources, &gate);
                            }
                        },
                        incoming = endpoint.accept() => {
                            let Some(incoming) = incoming else { break };
                            if handlers.len() >= 16 { incoming.refuse(); continue; }
                            let node = node.clone();
                            let resources = resources.clone();
                            let recovery_saved = recovery_saved.clone();
                            let replacement_ready = replacement_ready.clone();
                            let files = files.clone();
                            let services = services.clone();
                            let policy = policy.clone();
                            let clipboard = clipboard.clone();
                            let forwarding = forwarding.clone();
                            let web = web.clone();
                            let terminal = terminal.clone();
                            let commits = removal_commits.clone();
                            let policy_runtime = network_policy_for_listener.clone();
                            handlers.spawn(async move {
                                // The handshake has a finite budget. A large file has no
                                // total-duration cap: its stream enforces an idle timeout.
                                let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                                let accepted = tokio::time::timeout_at(deadline, async {
                                    if !recovery_saved.load(Ordering::Acquire) || !replacement_ready.load(Ordering::Acquire) {
                                        incoming.refuse();
                                        return Err("recovery card save confirmation required".into());
                                    }
                                    let mut accepting = incoming.accept()?;
                                    let alpn = accepting.alpn().await?;
                                    Ok::<_, ClientError>((accepting, alpn))
                                }).await;
                                let Ok(Ok((accepting, alpn))) = accepted else { return };
                                if alpn == crate::native_network::FUSED_MEMBER_ALPN {
                                    let _ = tokio::time::timeout_at(deadline, accepting).await;
                                    return;
                                }
                                if alpn == crate::connection_recovery::CONNECTION_RECOVERY_ALPN {
                                    let _ = tokio::time::timeout_at(deadline, async {
                                        let control = accepting.into_control().await?;
                                        resources.serve_member_repair(&control).await.map_err(ClientError::from)
                                    }).await;
                                    return;
                                }
                                if alpn == crate::web::WEB_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        let _ = web.receive(connection.into()).await;
                                    }
                                    return;
                                }
                                if alpn == crate::terminal::TERMINAL_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        let _ = terminal.receive(connection.into()).await;
                                    }
                                    return;
                                }
                                if let Some(protocol) = crate::forwarding::Protocol::from_alpn(&alpn) {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        let _ = forwarding.receive(connection.into(), protocol).await;
                                    }
                                    return;
                                }
                                if crate::clipboard::CLIPBOARD_ALPNS.contains(&alpn.as_slice()) {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        let _ = clipboard.receive(connection.into()).await;
                                    }
                                    return;
                                }
                                if alpn == crate::file_transfer::FILE_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        if policy.refresh_access().await.is_err() {
                                            connection.close(1u32.into(), b"file authorization unavailable");
                                            return;
                                        }
                                        files.receive(connection.into());
                                    }
                                    return;
                                }
                                if alpn == crate::service_policy::POLICY_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        let _ = crate::native_services::serve_policy(connection, policy, deadline, commits).await;
                                    }
                                    return;
                                }
                                if alpn == crate::device_operation::DEVICE_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        let _ = tokio::time::timeout_at(deadline, crate::native_device_management::serve_device(connection, node, services, files)).await;
                                    }
                                    return;
                                }
                                if alpn == crate::credential_custody::CUSTODY_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting).await {
                                        let _ = tokio::time::timeout_at(deadline, crate::native_custody::serve_custody(connection, node, services, files)).await;
                                    }
                                    return;
                                }
                                if alpn == crate::device_operation::DEVICE_RESULT_ALPN {
                                    let _ = tokio::time::timeout_at(deadline, async {
                                        let connection = Arc::new(accepting.into_control().await?);
                                        crate::native_device_management::serve_result(connection.retain_control(), node).await
                                    }).await;
                                    return;
                                }
                                if alpn == crate::device_protocol::DEPARTURE_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting.into_control()).await {
                                        let control = Arc::new(connection).retain_control();
                                        let _ = crate::native_device_management::serve_departure(
                                            control, &node, &services, &files, deadline,
                                        ).await;
                                    }
                                    return;
                                }
                                if alpn == crate::device_protocol::REMOVAL_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting.into_control()).await {
                                        let _ = crate::native_device_management::serve_removal_notice(
                                            Arc::new(connection).retain_control(), &node, deadline,
                                        ).await;
                                    }
                                    return;
                                }
                                if alpn == crate::management_recovery::MANAGEMENT_RECOVERY_ALPN {
                                    let _ = tokio::time::timeout_at(deadline, async {
                                        let connection = Arc::new(accepting.into_control().await?);
                                        let connection = connection.retain_control();
                                        let result = NativeNetwork::serve_recovery_exchange(
                                            crate::manual_admission::AdmissionNode::Shared(&node), &connection,
                                        ).await;
                                        policy.refresh_access().await?;
                                        result.map(|_| ()).map_err(ClientError::from)
                                    }).await;
                                    return;
                                }
                                if alpn == crate::service_policy::GUEST_ALPN {
                                    let _ = tokio::time::timeout_at(deadline, async {
                                        let connection = Arc::new(accepting.into_control().await?);
                                        crate::native_services::serve_guest(connection.retain_control(), policy).await
                                    }).await;
                                    return;
                                }
                                if alpn == ADMISSION_RECEIPT_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting.into_control()).await {
                                        let connection = Arc::new(connection).retain_control();
                                        let _ = crate::manual_admission::serve_admission_receipt(&node, &connection).await;
                                        connection.close(0u32.into(), b"admission receipt ended");
                                    }
                                    return;
                                }
                                #[cfg(feature = "rtc-probe")]
                                if alpn == crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN {
                                    if let Ok(Ok(connection)) =
                                        tokio::time::timeout_at(deadline, accepting.into_control()).await
                                    {
                                        let handler = node
                                            .lock()
                                            .await
                                            .active_improvement_handler(resources.clone());
                                        let _ = tokio::time::timeout_at(
                                            deadline,
                                            iroh::protocol::ControlProtocolHandler::accept(
                                                &handler, connection,
                                            ),
                                        )
                                        .await;
                                    }
                                    return;
                                }
                                if alpn == crate::policy_rescue::POLICY_SYNC_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting.into_control()).await {
                                        let _ = crate::native_network_policy::handle_incoming_policy_sync(
                                            &connection,
                                            &node,
                                            &resources,
                                            &policy_runtime,
                                        )
                                        .await;
                                    }
                                    return;
                                }
                                if alpn == crate::policy_rescue::POLICY_RESCUE_ALPN {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting.into_control()).await {
                                        let _ = crate::native_network_policy::handle_incoming_policy_rescue(
                                            &connection,
                                            &node,
                                            &resources,
                                            &policy_runtime,
                                        )
                                        .await;
                                    }
                                    return;
                                }
                                if matches!(alpn.as_slice(), ADMISSION_ROTATION_ALPN | ROTATION_DELIVERY_ALPN) {
                                    if let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, accepting.into_control()).await {
                                        let connection = Arc::new(connection).retain_control();
                                        let result = NativeNetwork::receive_current_rotation(&node, &connection).await;
                                        if result.is_ok() {
                                            let _ = tokio::time::timeout_at(deadline, connection.revocation_handle().closed()).await;
                                        }
                                    }
                                    return;
                                }
                                let _ = tokio::time::timeout_at(deadline, async {
                                    if matches!(alpn.as_slice(), ADMISSION_REQUEST_ALPN | PRECODE_REQUEST_ALPN) {
                                        let connection = Arc::new(accepting.into_control().await?);
                                        serve_admission(connection.retain_control(), node, policy).await
                                    } else {
                                        let connection = accepting.await?;
                                        let result = async {
                                            let (send, recv) = connection.accept_bi().await?;
                                            crate::member_message::serve(send, recv).await?;
                                            // Await the caller's close, so the final reply is delivered.
                                            connection.closed().await;
                                            Ok::<_, ClientError>(())
                                        }.await;
                                        connection.close(0u32.into(), b"client exchange ended");
                                        result
                                    }
                                }).await;
                            });
                        },
                        _ = handlers.join_next(), if !handlers.is_empty() => {},
                    }
                }
                handlers.abort_all();
                network_policy_for_listener.shutdown().await;
                background.shutdown().await;
                standby.stop().await;
                while handlers.join_next().await.is_some() {}
                // Drop also reaches this owned listener through its cancel
                // guard. Keep the endpoint alive while QUIC close frames are
                // drained, so peer forwarding sockets need not wait for idle
                // timeout after the local owners have already ended.
                resources.clear_member_session_handler();
                endpoint.close().await;
                member_sessions.close_and_wait().await;
            })
        };
        let drop_cancel = cancel.clone().drop_guard();
        Ok(Self {
            policy,
            service_handles,
            service_sync_notify,
            auto_service_sync,
            node,
            resources,
            _file_owner: crate::native_file_transfer::FileOwner(files.clone()),
            files,
            services,
            _clipboard_owner: crate::native_clipboard::ClipboardOwner(clipboard.clone()),
            clipboard,
            notifications,
            _forwarding_owner: crate::native_forwarding::ForwardingOwner(forwarding.clone()),
            forwarding,
            _web_owner: crate::native_web::WebOwner(web.clone()),
            web,
            #[cfg(not(target_arch = "wasm32"))]
            _web_proxy_owner: crate::native_web_proxy::WebProxyOwner(web_proxy.clone()),
            #[cfg(not(target_arch = "wasm32"))]
            web_proxy,
            _terminal_owner: crate::native_terminal::TerminalOwner(terminal.clone()),
            terminal,
            _desktop_input_owner: crate::native_desktop_input::DesktopInputOwner(
                desktop_input.clone(),
            ),
            desktop_input,
            desktop_stream,
            virtual_network,
            _virtual_network_owner: virtual_network_owner,
            link_probes,
            cancel,
            _drop_cancel: drop_cancel,
            listener: Mutex::new(Some(listener)),
            removal_commits,
            recovery_export_origin: RecoveryExportOrigin(rand::random()),
            recovery_saved,
            replacement_ready,
            replacement_qualification,
            admission_operation: Mutex::new(()),
            pairing_deliveries: Default::default(),
            rotation_confirmation,
            network_policy,
        })
    }
}

#[derive(Clone)]
struct MemberSessionRegistry {
    mounted: Arc<MountedSessions>,
    tasks: tokio_util::task::TaskTracker,
    cancel: CancellationToken,
}

type MountedSessions = std::sync::Mutex<BTreeMap<EndpointId, MemberDatagramOwner>>;

struct MemberSessionMount {
    sessions: Arc<MountedSessions>,
    peer: EndpointId,
    lease: DatagramLease,
}

impl Drop for MemberSessionMount {
    fn drop(&mut self) {
        let mut mounted = self.sessions.lock().unwrap();
        if mounted
            .get(&self.peer)
            .is_some_and(|owner| self.lease.belongs_to(&owner.scheduler))
        {
            mounted.remove(&self.peer);
        }
    }
}

impl MemberSessionRegistry {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            mounted: Arc::default(),
            tasks: tokio_util::task::TaskTracker::new(),
            cancel,
        }
    }

    fn try_spawn<F>(
        &self,
        peer: EndpointId,
        stable_id: usize,
        is_current: impl FnOnce() -> bool,
        start: impl FnOnce(CancellationToken) -> (MemberDatagramOwner, F),
    ) -> Option<DatagramLease>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        // Check selection and publish the owner under the same lock. A late
        // accept must not replace a newer dial, or see a half-mounted writer.
        let mut mounted = self.mounted.lock().unwrap();
        if self.cancel.is_cancelled() || self.tasks.is_closed() || !is_current() {
            return None;
        }
        if let Some(owner) = mounted.get(&peer)
            && owner.stable_id == stable_id
        {
            return Some(owner.scheduler.lease());
        }
        let (owner, task) = start(self.cancel.clone());
        let lease = owner.scheduler.lease();
        // Drop synchronously, even if the previous reader is still draining.
        drop(mounted.insert(peer, owner));
        let mount = MemberSessionMount {
            sessions: self.mounted.clone(),
            peer,
            lease: lease.clone(),
        };
        // Register before close_and_wait can run, but release the lock before
        // handing Tokio a future whose drop guard also takes it.
        let session = self.tasks.track_future(async move {
            let _mount = mount;
            task.await;
        });
        drop(mounted);
        tokio::spawn(session);
        Some(lease)
    }

    async fn close_and_wait(&self) {
        {
            let mut mounted = self.mounted.lock().unwrap();
            self.tasks.close();
            mounted.clear();
        }
        self.tasks.wait().await;
    }
}

fn mount_member_session(
    registry: &MemberSessionRegistry,
    members: &native_member_services::MemberServices,
    resources: &Arc<ResourceEndpoint>,
    connection: &iroh::endpoint::MemberConnection,
) -> Option<DatagramLease> {
    let peer = connection.remote_id();
    let stable_id = connection.stable_id();
    registry.try_spawn(
        peer,
        stable_id,
        || {
            resources.member_fusion.as_ref().is_some_and(|(fusion, _)| {
                fusion
                    .selected_connection(peer)
                    .is_some_and(|live| live.stable_id() == stable_id)
            })
        },
        |cancel| {
            resources.wake_peer_background_backoff(peer);
            let session_cancel = cancel.clone();
            let owner = MemberDatagramOwner::mount(connection, cancel);
            let scheduler = owner.scheduler.clone();
            let relay_registration = members.member_relay.transport.track(connection);
            let path_events = connection.path_events();
            let link_events = native_member_links::session_events(connection);
            let connection = connection.clone();
            let members = members.clone();
            let resources = resources.clone();
            (owner, async move {
                let _relay_registration = relay_registration;
                if connection.side().is_server() {
                    resources.schedule_member_contact_observation(
                        connection.clone(),
                        "could not save inbound member data path",
                    );
                }
                let serving = Box::pin(native_member_services::receive(
                    connection.clone(),
                    members,
                    path_events,
                    scheduler,
                ));
                tokio::join!(
                    native_member_links::observe_session(&connection, &resources, link_events),
                    serving
                );
                if !session_cancel.is_cancelled() {
                    resources.notify_member_session_closed();
                }
            })
        },
    )
}

impl NativeClient {
    pub async fn status(&self) -> ClientStatus {
        let client_runtime = self.runtime();
        let node = client_runtime.node.lock().await;
        client_runtime.status_of(&node).await
    }
}

impl NativeClient {
    pub async fn virtual_network_status(&self) -> VirtualNetworkStatusDto {
        self.runtime().virtual_network.status()
    }

    /// Android's registry epoch brackets the state-locked candidate read. Never
    /// associate candidates from an interrupted read with the replacement Wi-Fi.
    #[cfg(target_os = "android")]
    pub async fn android_subnet_inventory(
        &self,
    ) -> (VirtualNetworkStatusDto, Option<WifiSelection>) {
        use crate::virtual_network::tun::android::wifi_epoch;
        let before = wifi_epoch();
        let mut status = self.virtual_network_status().await;
        let selection = WifiSelection::observe(before, wifi_epoch())
            .filter(|_| !status.local_physical_subnets.is_empty());
        if selection.is_none() {
            status.local_physical_subnets.clear();
        }
        (status, selection)
    }

    #[cfg(target_os = "android")]
    pub async fn advertise_selected_subnet(
        &self,
        selection: Option<WifiSelection>,
        cidr: String,
        label: Option<String>,
        route_id: Option<String>,
        backup_for: Option<String>,
    ) -> Result<miocube_types::DigestId, ClientError> {
        use crate::virtual_network::tun::android::wifi_epoch;
        let runtime = self.runtime();
        WifiSelection::publish(
            selection,
            wifi_epoch,
            &runtime.node,
            runtime
                .virtual_network
                .advertise_offer(cidr, label, route_id, backup_for),
        )
        .await
    }

    /// A row action can only rebind the signed offer the user selected.
    #[cfg(target_os = "android")]
    pub async fn reconfirm_selected_subnet(
        &self,
        selection: Option<WifiSelection>,
        offer_id: miocube_types::DigestId,
    ) -> Result<miocube_types::DigestId, ClientError> {
        use crate::virtual_network::tun::android::wifi_epoch;
        let runtime = self.runtime();
        WifiSelection::publish(
            selection,
            wifi_epoch,
            &runtime.node,
            runtime.virtual_network.reconfirm_offer(offer_id),
        )
        .await
    }

    pub async fn set_virtual_network_enabled(
        &self,
        enabled: bool,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        self.runtime().virtual_network.set_enabled(enabled).await
    }

    /// A notification belongs to one VPN lease, not to the whole client.
    #[cfg(any(target_os = "android", feature = "miocube-test-hooks"))]
    pub async fn disable_virtual_network_for_android_lease(
        &self,
        generation: u64,
    ) -> Result<(), ClientError> {
        self.runtime()
            .virtual_network
            .disable_if_android_lease_matches(generation)
            .await
    }

    pub async fn set_virtual_network_pool(
        &self,
        ipv4_cidr: String,
        ipv6_ula: Option<String>,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        self.runtime()
            .virtual_network
            .set_pool(ipv4_cidr, ipv6_ula)
            .await
    }

    pub async fn claim_virtual_network_conflict_ip(
        &self,
        ipv4: Option<Ipv4Addr>,
        ipv6: Option<std::net::Ipv6Addr>,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        self.runtime()
            .virtual_network
            .claim_conflict_ip(ipv4, ipv6)
            .await
    }

    pub async fn claim_virtual_network_ip_salt(
        &self,
        ipv4_salt: Option<u32>,
        ipv6_salt: Option<u32>,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        self.runtime()
            .virtual_network
            .claim_ip_salt(ipv4_salt, ipv6_salt)
            .await
    }

    pub(crate) fn resolve_virtual_network_peer(
        &self,
        selector: &miocube_types::host_ipc::LocalApiPeerSelector,
    ) -> Result<miocube_types::VerifyingKeyId, miocube_types::host_ipc::LocalApiErrorCode> {
        self.runtime().virtual_network.resolve_peer(selector)
    }

    pub(crate) fn resolve_virtual_network_offer(
        &self,
        selector: &miocube_types::host_ipc::LocalApiOfferSelector,
        provider: Option<miocube_types::VerifyingKeyId>,
    ) -> Result<miocube_types::DigestId, miocube_types::host_ipc::LocalApiErrorCode> {
        self.runtime()
            .virtual_network
            .resolve_offer(selector, provider)
    }

    pub(crate) fn subnet_conflicts(
        &self,
        query: &miocube_types::virtual_network::SubnetConflictQuery,
    ) -> Result<
        miocube_types::virtual_network::SubnetConflictPage,
        miocube_types::host_ipc::LocalApiErrorCode,
    > {
        self.runtime().virtual_network.subnet_conflicts(query)
    }

    pub async fn list_virtual_network_routes(
        &self,
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        self.runtime().virtual_network.list_routes()
    }

    pub async fn advertise_virtual_network_route(
        &self,
        cidr: String,
        label: Option<String>,
        route_id: Option<String>,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        self.runtime()
            .virtual_network
            .advertise_route(cidr, label, route_id)
            .await
    }

    pub async fn advertise_virtual_network_route_ex(
        &self,
        cidr: String,
        label: Option<String>,
        backup_for: Option<String>,
    ) -> Result<([u8; 32], SubnetRouteViewDto), ClientError> {
        self.runtime()
            .virtual_network
            .advertise_route_ex(cidr, label, None, backup_for)
            .await
    }

    pub async fn advertise_virtual_network_offer(
        &self,
        cidr: String,
        label: Option<String>,
        route_id: Option<String>,
        backup_for_route_id: Option<String>,
    ) -> Result<miocube_types::DigestId, ClientError> {
        self.runtime()
            .virtual_network
            .advertise_offer(cidr, label, route_id, backup_for_route_id)
            .await
    }

    pub async fn unaccept_virtual_network_route_view(
        &self,
        route_id: String,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        self.runtime()
            .virtual_network
            .unaccept_route_view(route_id)
            .await
    }

    pub async fn approve_virtual_network_offer(
        &self,
        offer_id: [u8; 32],
        approve_as_backup_for: Option<String>,
        priority: Option<u16>,
    ) -> Result<(String, u32), ClientError> {
        self.runtime()
            .virtual_network
            .approve_offer(
                SubnetOfferTarget::Id(miocube_types::DigestId::from_bytes(offer_id)),
                approve_as_backup_for.as_deref(),
                priority,
            )
            .await
    }

    pub async fn revoke_virtual_network_offer(
        &self,
        offer_id: [u8; 32],
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        let runtime = self.runtime();
        runtime
            .virtual_network
            .revoke_offer(SubnetOfferTarget::Id(miocube_types::DigestId::from_bytes(
                offer_id,
            )))
            .await?;
        runtime.virtual_network.list_routes()
    }

    pub async fn withdraw_virtual_network_offer(
        &self,
        offer_id: [u8; 32],
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        let runtime = self.runtime();
        runtime
            .virtual_network
            .withdraw_offer(SubnetOfferTarget::Id(miocube_types::DigestId::from_bytes(
                offer_id,
            )))
            .await?;
        runtime.virtual_network.list_routes()
    }

    pub async fn withdraw_virtual_network_route(
        &self,
        route_id: String,
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        self.runtime()
            .virtual_network
            .withdraw_route(route_id)
            .await
    }

    pub async fn approve_virtual_network_route(
        &self,
        route_id: String,
        provider: VerifyingKey,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        self.runtime()
            .virtual_network
            .approve_route(route_id, provider)
            .await
    }

    pub async fn revoke_virtual_network_route_approval(
        &self,
        route_id: String,
        provider: VerifyingKey,
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        self.runtime()
            .virtual_network
            .revoke_route_approval(route_id, provider)
            .await
    }

    pub async fn accept_virtual_network_route(
        &self,
        route_id: String,
        mode: SubnetAcceptMode,
        preferred_provider: Option<VerifyingKey>,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        self.runtime()
            .virtual_network
            .accept_route(route_id, mode, preferred_provider)
            .await
    }

    pub async fn unaccept_virtual_network_route(
        &self,
        route_id: String,
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        self.runtime()
            .virtual_network
            .unaccept_route(route_id)
            .await
    }

    pub async fn get_virtual_network_acl(
        &self,
        provider: Option<VerifyingKey>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        self.runtime().virtual_network.get_acl(provider)
    }

    pub async fn update_virtual_ip_rule(
        &self,
        provider: Option<VerifyingKey>,
        peer: VerifyingKey,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        self.runtime()
            .virtual_network
            .set_rule(
                provider,
                peer,
                VirtualNetworkRuleTarget::VirtualIp,
                selector,
                effect,
            )
            .await
    }

    pub async fn update_subnet_rule(
        &self,
        provider: Option<VerifyingKey>,
        route_id: String,
        peer: VerifyingKey,
        sub_prefix: Option<String>,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        self.runtime()
            .virtual_network
            .set_rule(
                provider,
                peer,
                VirtualNetworkRuleTarget::Subnet {
                    route_id: &route_id,
                    sub_prefix: sub_prefix.as_deref(),
                },
                selector,
                effect,
            )
            .await
    }

    pub async fn set_virtual_ip_acl(
        &self,
        provider: VerifyingKey,
        rules: Vec<VirtualIpRuleDto>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        self.runtime()
            .virtual_network
            .set_virtual_ip_acl(provider, rules)
            .await
    }

    pub async fn set_subnet_acl(
        &self,
        provider: VerifyingKey,
        rules: Vec<SubnetRuleDto>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        self.runtime()
            .virtual_network
            .set_subnet_acl(provider, rules)
            .await
    }

    pub fn set_virtual_network_service_mode(&self, service_mode: bool) {
        let mut host = self.host.write().expect("native host capabilities");
        host.windows_service = service_mode;
        self.runtime()
            .virtual_network
            .set_service_mode(service_mode);
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub fn observe_test_vn_send(
        &self,
        peer: EndpointId,
        budget: usize,
    ) -> Option<impl Fn() -> u64 + use<>> {
        self.runtime()
            .virtual_network
            .observe_test_vn_send(peer, budget)
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub async fn install_test_virtual_network_tun(
        &self,
        tun: Arc<dyn crate::virtual_network::tun::TestTun>,
        allow_loopback_lan: bool,
    ) {
        self.runtime()
            .virtual_network
            .install_test_tun(tun, allow_loopback_lan)
            .await;
    }
}

impl NativeClientRuntime {
    async fn status_of(&self, node: &NativeNetwork) -> ClientStatus {
        Self::read_status(
            node,
            self.recovery_saved.load(Ordering::Acquire),
            self.replacement_ready.load(Ordering::Acquire),
        )
        .await
    }

    pub(crate) async fn read_status(
        node: &NativeNetwork,
        recovery_saved: bool,
        replacement_ready: bool,
    ) -> ClientStatus {
        let admission_attempt = Self::read_admission_attempt(node).await.ok().flatten();
        let manual_rejected = if let Some(attempt) = admission_attempt {
            attempt.progress == ApplicationProgress::Rejected
        } else {
            node.manual_request_declined().await.unwrap_or(false)
        };
        let status = node.status();
        let membership_ended = node.membership_ended();
        let member_display_names = node
            .device_naming
            .names
            .display_names(status.members.iter().map(|(id, _)| *id));
        ClientStatus {
            display_name: node
                .device_naming
                .names
                .name(status.node_id)
                .map(str::to_owned),
            has_device_alias: node.device_naming.has_alias(),
            member_display_names,
            node: status,
            admission: node.admission_stage(),
            admission_attempt,
            recovery_exported: read_recovery_state(node)
                .map(|state| state.is_some_and(|state| state.exported))
                .ok(),
            recovery_saved,
            holds_genesis: node.directory.join("genesis.credential").is_file(),
            manual_rejected,
            membership_ended,
            replacement_ready,
        }
    }
}

impl NativeClient {
    /// Persist this device's display name, including while its peers are offline.
    pub async fn set_device_display_name(&self, display_name: &str) -> Result<(), ClientError> {
        let alias = DeviceAlias::new(display_name)?;
        let _transition = self.migration.transition.lock().await;
        let client_runtime = self.runtime();
        client_runtime
            .policy
            .edit_device_name(|naming, key| naming.set_alias(key, &alias))
            .await?;
        client_runtime.notify_service_sync();
        Ok(())
    }

    /// Clear the explicit alias and publish the current machine name.
    pub async fn use_system_device_name(&self) -> Result<(), ClientError> {
        let name = host_device_name().ok_or("system device name unavailable")?;
        let _transition = self.migration.transition.lock().await;
        let client_runtime = self.runtime();
        client_runtime
            .policy
            .edit_device_name(|naming, key| naming.set_system_name(key, &name))
            .await?;
        client_runtime.notify_service_sync();
        Ok(())
    }
}

impl NativeClientRuntime {
    async fn read_membership(
        &self,
        node: &NativeNetwork,
        scope: ViewScope,
    ) -> Result<MembershipRead, ClientError> {
        // An already handed-off SQLite commit can publish even if its original
        // waiter dropped the node lock. Validate the cursor after sampling policy too.
        loop {
            let cursor = node.store.changes.cursor();
            let pending_admissions = if scope == ViewScope::Members {
                Vec::new()
            } else {
                node.store.pending_admissions().await?
            };
            let status = self.status_of(node).await;
            let services = self.services.lock().await;
            let guest = services.local_guest_status(node)?;
            if cursor != node.store.changes.cursor() {
                continue;
            }
            let view = MembershipView::project(
                MembershipFacts {
                    cursor,
                    local: status.node.node_id,
                    members: &status.node.members,
                    stage: status.stage_facts(guest.as_ref().map(|guest| guest.phase)),
                    pending_admissions: pending_admissions
                        .into_iter()
                        .map(|r| (r.applicant, r.request_id)),
                    admission_display_names: &node.device_naming.names,
                },
                scope,
            );
            return Ok(MembershipRead {
                status,
                guest,
                view,
            });
        }
    }

    async fn runtime_snapshot(&self) -> Result<ClientStateSnapshot, ClientError> {
        let node = self.node.lock().await;
        let MembershipRead {
            status,
            guest,
            view,
        } = self
            .read_membership(&node, ViewScope::PendingAdmissions)
            .await?;
        let pending_admissions = view
            .pending_admissions
            .into_iter()
            .map(|row| AdmissionRequest {
                applicant: row.applicant,
                request_id: row.request_id,
            })
            .collect::<Vec<_>>();
        let admission_history = node.store.admission_history().await?;
        let admission_display_names = node.device_naming.names.display_names(
            pending_admissions
                .iter()
                .map(|request| request.applicant)
                .chain(admission_history.iter().map(|entry| entry.applicant)),
        );
        Ok(ClientStateSnapshot {
            status,
            stage: view.stage,
            guest,
            pending_admissions,
            admission_display_names,
            admission_history,
            admission_rotation: node.rotation_progress().await?,
            network_migration: None,
            device_operations: crate::native_device_management::operation_state(&node)?,
            cursor: view.cursor,
        })
    }
}

impl NativeClient {
    /// Durable progress of the selected local admission. An unavailable path
    /// leaves this state intact and is reported by the admission operation.
    pub async fn admission_attempt(&self) -> Result<Option<AdmissionAttempt>, ClientError> {
        let client_runtime = self.runtime();
        NativeClientRuntime::read_admission_attempt(&*client_runtime.node.lock().await).await
    }
}

impl NativeClientRuntime {
    async fn remember_existing_admission(node: &NativeNetwork) -> Result<(), ClientError> {
        if node.join.is_some()
            && node.store.local_admission_progress().await?.is_none()
            && let Ok(Some(attempt)) = Self::read_admission_attempt(node).await
        {
            node.store
                .save_local_admission_progress(attempt.request_id, attempt.progress)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn read_admission_attempt(
        node: &NativeNetwork,
    ) -> Result<Option<AdmissionAttempt>, ClientError> {
        let Some(binding) = node.join else {
            return Ok(None);
        };
        let Some(invitation) = crate::client_contact::load_invitation(node)? else {
            return Ok(None);
        };
        if invitation.material()? != binding.invitation {
            return Err("saved invitation does not match the local request".into());
        }
        let code = invitation.code()?;
        let request_id = code.map_or(binding.request_id, |code| {
            code.request_id(binding.request_id)
        });
        let stage = node.admission_stage();
        let progress = match node.store.local_admission_progress().await? {
            Some((attempt, authorization)) if attempt.request_id == request_id => {
                if attempt.progress == ApplicationProgress::Delivered
                    && authorization.is_some_and(|id| {
                        node.store
                            .membership_authorization_valid(id, node.node_key.verifying_key())
                    })
                    && p2panda_core::VerifyingKey::from_bytes(binding.invitation.contact.as_bytes())
                        .is_ok_and(|provider| node.is_admin(provider))
                {
                    ApplicationProgress::Authorized
                } else {
                    attempt.progress
                }
            }
            Some(_) => ApplicationProgress::Created,
            None => match stage {
                // Upgraded stores already have verified material from the
                // original request, even if the progress marker is absent.
                AdmissionStage::Complete => ApplicationProgress::Complete,
                AdmissionStage::PendingMaterials => ApplicationProgress::Authorized,
                _ => ApplicationProgress::Created,
            },
        };
        let progress = match (progress, stage) {
            _ if code.is_none() && node.manual_request_declined().await? => {
                ApplicationProgress::Rejected
            }
            (ApplicationProgress::Authorized, AdmissionStage::Complete) => {
                ApplicationProgress::Complete
            }
            (ApplicationProgress::Complete, AdmissionStage::PendingMaterials) => {
                ApplicationProgress::Authorized
            }
            _ => progress,
        };
        Ok(Some(AdmissionAttempt {
            request_id,
            progress,
        }))
    }
}

impl NativeClient {
    pub fn address(&self) -> EndpointAddr {
        let client_runtime = self.runtime();
        client_runtime.resources.addr()
    }

    pub fn tcp_listen_addrs(&self) -> Vec<std::net::SocketAddr> {
        let client_runtime = self.runtime();
        client_runtime.resources.tcp_listen_addrs()
    }
    /// Ensure formal mesh members are allowed by default when enabling a local
    /// service whose rule has not been switched to an explicit allowlist.
    /// Existing per-device subtractive `denied` entries are always preserved.
    pub(crate) async fn ensure_members_default_allow(
        &self,
        service: crate::service_policy::Service,
    ) {
        let Ok(snapshot) = self.local_service_snapshot(false, false).await else {
            return;
        };
        let access = &snapshot.access;
        if !access.member(access.local) {
            return;
        }
        let current = access.ledger.rule(access.local, service);
        if current.revision.is_some() || current.rule.members || !current.rule.allowed.is_empty() {
            return;
        }
        let mut rule = current.rule;
        rule.members = true;
        if !service.guest_supported() {
            rule.guests = false;
        }
        let _ = self
            .set_service_rule(access.local, service, current.revision, rule)
            .await;
    }

    /// Explicit local opt-in. Membership alone never starts the receiver.
    pub async fn enable_files(&self, directory: impl AsRef<Path>) -> Result<(), ClientError> {
        self.enable_file_receiver(crate::native_file_transfer::ReceiveDirectory::Fixed(
            directory.as_ref().to_owned(),
        ))
        .await?;
        self.ensure_members_default_allow(crate::service_policy::Service::Files)
            .await;
        Ok(())
    }

    /// The saved mode and its effective location on this host.
    pub fn file_receive_folder(&self) -> Result<(FileReceiveFolder, PathBuf), ClientError> {
        let runtime = self.runtime();
        #[cfg(target_os = "linux")]
        let (folder, active) = runtime.policy.linux_receive_folder()?;
        #[cfg(not(target_os = "linux"))]
        let (folder, active) = (
            self.read_file_receive_folder()?,
            runtime.files.receive_directory()?,
        );
        let path = active.map_or_else(|| folder.directory(), Ok)?;
        Ok((folder, path))
    }

    #[cfg(not(target_os = "linux"))]
    fn read_file_receive_folder(&self) -> Result<FileReceiveFolder, ClientError> {
        match std::fs::read(&self.file_receive_preference) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(FileReceiveFolder::SystemDownloads)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Set the local preference and where new receives bind.
    /// Existing partial files and saved receipts keep their original paths.
    pub async fn set_file_receive_folder(
        &self,
        folder: FileReceiveFolder,
    ) -> Result<PathBuf, ClientError> {
        let _transition = self.migration.transition.lock().await;
        let selection = folder.clone();
        let directory =
            tokio::task::spawn_blocking(move || selection.writable_directory()).await??;
        #[cfg(target_os = "linux")]
        self.runtime()
            .policy
            .set_linux_receive_folder(folder, directory.clone())
            .await?;
        #[cfg(not(target_os = "linux"))]
        {
            let bytes = serde_json::to_vec(&folder)?;
            let preference = self.file_receive_preference.clone();
            tokio::task::spawn_blocking(move || {
                crate::native_files::replace_private_contents(&preference, &bytes)
            })
            .await??;
            self.runtime()
                .files
                .set_receive_directory(directory.clone());
        }
        Ok(directory)
    }

    pub async fn enable_preferred_files(&self) -> Result<(), ClientError> {
        let _transition = self.migration.transition.lock().await;
        #[cfg(target_os = "linux")]
        let folder = self.runtime().policy.linux_receive_preference();
        #[cfg(not(target_os = "linux"))]
        let folder = self.read_file_receive_folder()?;
        let directory = tokio::task::spawn_blocking(move || folder.writable_directory()).await??;
        self.enable_files(directory).await
    }

    #[cfg(windows)]
    pub async fn enable_downloads_files(&self) -> Result<(), ClientError> {
        self.enable_file_receiver(crate::native_file_transfer::ReceiveDirectory::Downloads)
            .await
    }

    async fn enable_file_receiver(
        &self,
        directory: crate::native_file_transfer::ReceiveDirectory,
    ) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let result = client_runtime
            .policy
            .enable_file_receiver(directory.clone())
            .await;
        // Linux restores the receiver before the host can repeat its opt-in.
        // Keep policy checks and reject attempts to change folders via enable.
        #[cfg(target_os = "linux")]
        if let Err(error) = &result
            && error.downcast_ref::<crate::file_transfer::FileError>()
                == Some(&crate::file_transfer::FileError::Busy)
            && !client_runtime.files.has_external_backend()
        {
            let crate::native_file_transfer::ReceiveDirectory::Fixed(path) = directory;
            if let Ok(path) = tokio::fs::canonicalize(path).await
                && client_runtime.files.enabled()
                && client_runtime.files.receive_directory()? == Some(path)
            {
                return Ok(());
            }
        }
        result
    }
}

impl NativeClient {
    pub async fn disable_files(&self) -> Result<(), ClientError> {
        self.runtime().policy.disable_file_receiver().await
    }
    pub fn files_enabled(&self) -> bool {
        let client_runtime = self.runtime();
        client_runtime.files.enabled()
    }
    pub async fn file_targets(&self) -> Result<Vec<iroh::EndpointId>, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let node = runtime.node.lock().await;
        if node.admission_stage() != AdmissionStage::Complete {
            return Ok(Vec::new());
        }
        let access = runtime.services.lock().await.access(&node).await?;
        access
            .auth
            .nodes()
            .into_iter()
            .map(|(peer, _)| peer)
            .filter(|&peer| peer != access.local && access.can_send(peer))
            .map(|peer| Ok(iroh::EndpointId::from_bytes(peer.as_bytes())?))
            .collect()
    }

    pub async fn send_file(
        &self,
        address: EndpointAddr,
        path: impl AsRef<Path>,
    ) -> Result<String, ClientError> {
        if self.runtime().files.has_external_backend() {
            return Err(crate::file_transfer::FileError::ServiceDisabled.into());
        }
        let selection = FileSelection::open(path).await?;
        self.send_file_source(
            address,
            selection.name,
            selection.size,
            selection.source,
            Some(selection.path),
        )
        .await
    }

    pub async fn send_selected_file(
        &self,
        peer: iroh::EndpointId,
        selection: FileSelection,
    ) -> Result<String, ClientError> {
        self.send_file_source(
            EndpointAddr::new(peer),
            selection.name,
            selection.size,
            selection.source,
            Some(selection.path),
        )
        .await
    }

    /// Start one file job from the source owned by the caller's selection.
    pub async fn start_file(
        &self,
        peer: iroh::EndpointId,
        name: String,
        size: u64,
        source: impl FileSource + Send + 'static,
    ) -> Result<String, ClientError> {
        self.send_file_source(EndpointAddr::new(peer), name, size, source, None)
            .await
    }

    pub(crate) async fn start_sealed_file(
        &self,
        peer: iroh::EndpointId,
        name: String,
        upload: crate::spool_file::SealedUpload,
    ) -> Result<(String, SendAttempt), ClientError> {
        let runtime = self.ready_file_sender().await?;
        Ok(runtime.files.start_sealed_file(
            runtime.resources.clone(),
            EndpointAddr::new(peer),
            name,
            upload,
        )?)
    }

    pub(crate) async fn start_companion_share(
        &self,
        peer: iroh::EndpointId,
        approved: Vec<(
            crate::native_file_transfer::DragFile,
            Arc<dyn crate::native_file_transfer::DragSource>,
        )>,
    ) -> Result<u64, ClientError> {
        #[cfg(any(windows, test))]
        {
            self.submit_share(peer, OwnedFileSelection::from_companion_share(approved)?)
                .await
        }
        #[cfg(not(any(windows, test)))]
        {
            // The shared service bridge also builds without a Windows user session.
            drop((peer, approved));
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into())
        }
    }

    pub(crate) async fn continue_companion_share(
        &self,
        task: &str,
        descriptor: crate::native_file_transfer::DragFile,
        source: Arc<dyn crate::native_file_transfer::DragSource>,
    ) -> Result<(), ClientError> {
        self.recover_file(task, SendRecovery::Companion { descriptor, source })
            .await
            .map(drop)
    }

    async fn send_file_source(
        &self,
        address: EndpointAddr,
        name: String,
        size: u64,
        source: impl FileSource + Send + 'static,
        path: Option<PathBuf>,
    ) -> Result<String, ClientError> {
        let runtime = self.ready_file_sender().await?;
        Ok(runtime.files.start_file(
            runtime.resources.clone(),
            address,
            name,
            size,
            source,
            path,
        )?)
    }

    /// Give one immutable device target to all the files in this selection.
    pub async fn submit_share(
        &self,
        peer: iroh::EndpointId,
        selection: OwnedFileSelection,
    ) -> Result<u64, ClientError> {
        let runtime = self.ready_file_sender().await?;
        let id = allocate_service_handle(&runtime.service_handles)?;
        runtime.files.submit_share(
            runtime.resources.clone(),
            EndpointAddr::new(peer),
            id,
            selection,
        )?;
        Ok(id)
    }

    async fn ready_file_sender(&self) -> Result<Arc<NativeClientRuntime>, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        client_runtime.policy.refresh_file_access().await?;
        Ok(client_runtime)
    }

    pub fn file_shares(&self) -> Vec<FileShareStatus> {
        self.runtime().files.share_status()
    }

    pub fn cancel_file_share(&self, id: u64) -> Result<bool, ClientError> {
        Ok(self.runtime().files.cancel_share(id)?)
    }

    /// Bounded UI history only. Android Downloads must enumerate
    /// pending_file_exports and acknowledge the durable handoff instead.
    pub fn received_files(&self) -> (u64, Vec<FileTaskStatus>) {
        let runtime = self.runtime();
        let tasks = &runtime.files.tasks;
        (tasks.receipt_revision(), tasks.received_files())
    }

    pub async fn file_receipts_changed_since(&self, revision: u64) -> Option<u64> {
        let runtime = self.runtime();
        tokio::select! {
            _ = runtime.cancel.cancelled() => None,
            next = runtime.files.tasks.receipt_changed_since(revision) => Some(next),
        }
    }

    pub fn file_tasks(&self) -> Vec<FileTaskStatus> {
        self.runtime().files.tasks.status()
    }

    async fn recover_file(
        &self,
        id: &str,
        recovery: SendRecovery,
    ) -> Result<SendAttempt, ClientError> {
        let runtime = self.ready_file_sender().await?;
        Ok(runtime
            .files
            .continue_send(runtime.resources.clone(), id, recovery)?)
    }

    /// Continue the paused task with its still-selected source and original peer.
    pub async fn continue_file(&self, id: &str) -> Result<(), ClientError> {
        self.recover_file(id, SendRecovery::Original)
            .await
            .map(drop)
    }

    /// Use a newly selected source only if it matches the paused task's content.
    pub async fn continue_file_from_path(
        &self,
        id: &str,
        path: PathBuf,
    ) -> Result<(), ClientError> {
        self.recover_file(id, SendRecovery::Path(path))
            .await
            .map(drop)
    }

    /// Rebind an owned, pathless file after checking the original receipt and content.
    /// The task owns the staging guard through subsequent pauses; no path is journaled.
    pub async fn continue_file_from_source(
        &self,
        id: &str,
        size: u64,
        source: impl FileSource + Send + 'static,
    ) -> Result<(), ClientError> {
        self.continue_file_from_source_attempt(id, size, source)
            .await
            .map(drop)
    }

    /// The uploading stream owns this attempt, not the next use of the task ID.
    pub(crate) async fn continue_file_from_source_attempt(
        &self,
        id: &str,
        size: u64,
        source: impl FileSource + Send + 'static,
    ) -> Result<SendAttempt, ClientError> {
        self.recover_file(
            id,
            SendRecovery::Staged {
                size,
                source: Box::new(source),
            },
        )
        .await
    }

    /// Ask whether the receiving device saved the original task. This never uploads a file.
    pub async fn check_file_result(&self, id: &str) -> Result<(), ClientError> {
        self.recover_file(id, SendRecovery::CheckResult)
            .await
            .map(drop)
    }

    /// Look up the file or directory that was published by a completed receive.
    pub async fn saved_file_path(&self, id: &str) -> Result<PathBuf, ClientError> {
        let task = self
            .runtime()
            .files
            .tasks
            .status_for(id)
            .ok_or("没有可打开的本机接收文件。")?;
        let path = task
            .saved_receive_path()
            .ok_or("没有可打开的本机接收文件。")?;
        let metadata = tokio::fs::symlink_metadata(path).await?;
        if (task.directory && !metadata.is_dir()) || (!task.directory && !metadata.is_file()) {
            return Err("保存位置的项目类型已更改。".into());
        }
        Ok(path.to_owned())
    }
    /// Forget a paused or completed outgoing task without contacting its recipient.
    pub fn abandon_file(&self, id: &str) -> Result<(), ClientError> {
        Ok(self.runtime().files.abandon(id)?)
    }

    /// Remove only the staging object owned by this paused incoming task.
    pub async fn clear_file_partial(&self, id: &str) -> Result<(), ClientError> {
        Ok(self.runtime().files.clear_receive(id, None).await?)
    }

    pub fn cancel_file(&self, id: &str) -> Result<bool, ClientError> {
        let client_runtime = self.runtime();
        Ok(client_runtime.files.cancel(id)?)
    }
    pub fn disconnect_file(&self, id: &str) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        Ok(client_runtime.files.tasks.disconnect(id)?)
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub async fn test_file_records(
        &self,
        address: EndpointAddr,
    ) -> Result<crate::data_stream::DataStream, ClientError> {
        let runtime = self.ready_file_sender().await?;
        Ok(runtime
            .files
            .test_file_records(runtime.resources.clone(), address)
            .await?)
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_drop_file_reply(&self, name: String, reply: crate::file_transfer::TestReply) {
        self.runtime().files.tasks.drop_next_reply(name, reply);
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_cut_file(&self, id: &str) -> Result<(), ClientError> {
        Ok(self.runtime().files.tasks.cut_carrier(id, true)?)
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_cut_file_after(&self, name: String, after: u64, permanent: bool) {
        self.runtime()
            .files
            .tasks
            .test_cut_after(name, after, permanent);
    }
    pub fn approve_file(&self, id: &str) -> Result<bool, ClientError> {
        let client_runtime = self.runtime();
        Ok(client_runtime.files.tasks.decide_file(id, true)?)
    }
    pub fn reject_file(&self, id: &str) -> Result<bool, ClientError> {
        let client_runtime = self.runtime();
        Ok(client_runtime.files.tasks.decide_file(id, false)?)
    }
    pub async fn invitation(&self) -> Result<ClientInvitation, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.ordinary_invitation(client_runtime.invitation_material().await?)
    }
    pub async fn saved_invitation(&self) -> Result<Option<ClientInvitation>, ClientError> {
        let client_runtime = self.runtime();
        let node = client_runtime.node.lock().await;
        Ok(crate::client_contact::load_invitation(&node)?)
    }
    pub async fn issue_precode(
        &self,
        expires: u64,
        max_uses: Option<u64>,
    ) -> Result<ClientInvitation, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        client_runtime
            .node
            .lock()
            .await
            .issue_precode_with(expires, max_uses, |code| {
                let (address, bootstrap) = client_runtime.resources.invitation_contact()?;
                let invitation = ClientInvitation::new(
                    code.invitation().encode(),
                    address,
                    Some(code.encode()),
                    bootstrap,
                )?;
                let _link = zeroize::Zeroizing::new(invitation.text()?);
                Ok(invitation)
            })
            .await
    }
    /// Revoke future redemptions of this node's precode using the issued invitation.
    /// Existing membership and committed admissions remain independent of the code.
    pub async fn revoke_precode(&self, invitation: &ClientInvitation) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let code = invitation.code()?.ok_or("not a precode")?;
        Ok(client_runtime
            .node
            .lock()
            .await
            .revoke_precode(&code)
            .await?)
    }
    pub async fn precode_uses(&self, invitation: &ClientInvitation) -> Result<u64, ClientError> {
        let client_runtime = self.runtime();
        let code = invitation.code()?.ok_or("not a precode")?;
        let status = client_runtime
            .node
            .lock()
            .await
            .precode_usage_status(&code)
            .await?;
        if !status.count_trusted {
            return Err("untrusted precode count".into());
        }
        status
            .saved_uses
            .ok_or_else(|| "precode count unavailable".into())
    }
    pub async fn requests(&self) -> Result<Vec<AdmissionRequest>, ClientError> {
        Ok(self
            .requests_with_display_names()
            .await?
            .into_iter()
            .map(|(request, _)| request)
            .collect())
    }

    /// Pending requests paired with the latest authenticated display name.
    pub async fn requests_with_display_names(
        &self,
    ) -> Result<Vec<(AdmissionRequest, Option<String>)>, ClientError> {
        let snapshot = self.membership_view(ViewScope::PendingAdmissions).await?;
        Ok(snapshot
            .view
            .pending_admissions
            .into_iter()
            .map(|row| {
                (
                    AdmissionRequest {
                        applicant: row.applicant,
                        request_id: row.request_id,
                    },
                    row.display_name,
                )
            })
            .collect())
    }

    /// The latest locally handled attempts, including historical delivery
    /// outcomes whose original membership authorization no longer applies.
    pub async fn admission_history(&self) -> Result<Vec<AdmissionHistoryEntry>, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let mut node = client_runtime.node.lock().await;
        node.recover_admission_state().await?;
        Ok(node.store.admission_history().await?)
    }

    pub(crate) async fn admission_history_with_display_names(
        &self,
    ) -> Result<Vec<(AdmissionHistoryEntry, Option<String>)>, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let mut node = client_runtime.node.lock().await;
        node.recover_admission_state().await?;
        Ok(node
            .store
            .admission_history()
            .await?
            .into_iter()
            .map(|entry| {
                let name = node
                    .device_naming
                    .names
                    .name(entry.applicant)
                    .map(str::to_owned);
                (entry, name)
            })
            .collect())
    }

    /// Host decisions apply only to a still-pending attempt, never to a
    /// previously granted delivery that the applicant can resume.
    pub async fn decide_admission(
        &self,
        request: &AdmissionRequest,
        approve: bool,
    ) -> Result<(), ClientError> {
        if approve {
            self.approve_with_mode(request, ApprovalMode::PendingOnly)
                .await?;
            Ok(())
        } else {
            self.reject(request).await
        }
    }

    pub async fn reject(&self, request: &AdmissionRequest) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        Ok(client_runtime
            .node
            .lock()
            .await
            .reject_manual_admission(request)
            .await?)
    }
    /// Explicitly start another ordinary request after rejection or removal.
    pub async fn new_manual_attempt(
        &self,
        invitation: &ClientInvitation,
    ) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        let _operation = client_runtime.admission_operation.lock().await;
        client_runtime.begin_new_manual_attempt(invitation).await
    }

    /// Explicitly start a fresh request under this device identity. The full
    /// invitation may be an ordinary invitation or a new precode. Newly
    /// imported contact facilities take effect the next time the SDK opens.
    pub async fn new_rejoin_attempt(
        &self,
        invitation: &ClientInvitation,
    ) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        let _operation = client_runtime.admission_operation.lock().await;
        client_runtime
            .policy
            .update_membership(async |node| {
                if !node.store.known_removed(node.node_key.verifying_key()) {
                    return Err("no ended membership to rejoin".into());
                }
                let code = invitation.code()?;
                if let Some(saved) = crate::client_contact::load_invitation(node)? {
                    let same_code = code == saved.code()?;
                    if node.rejoin_pending
                        && same_code
                        && invitation.material()? == saved.material()?
                    {
                        return Ok(());
                    }
                    if code.is_some() && same_code {
                        return Err("rejoining with a precode requires a new code".into());
                    }
                }
                NativeClientRuntime::start_admission_attempt(node, invitation).await
            })
            .await
    }
}

#[cfg(not(target_os = "linux"))]
fn file_receive_preference(node: &Path) -> PathBuf {
    node.join("client.file-receive-folder")
}

impl NativeClientRuntime {
    async fn begin_new_manual_attempt(
        &self,
        invitation: &ClientInvitation,
    ) -> Result<(), ClientError> {
        self.policy
            .update_membership(async |node| {
                let removed = node.membership_ended();
                if invitation.code()?.is_some()
                    || (!removed && !node.manual_request_declined().await?)
                {
                    return Err("no declined manual request or ended membership".into());
                }
                Self::start_admission_attempt(node, invitation).await
            })
            .await
    }

    async fn start_admission_attempt(
        node: &mut NativeNetwork,
        invitation: &ClientInvitation,
    ) -> Result<(), ClientError> {
        let material = invitation.material()?;
        if material.anchor != node.anchor {
            return Err("invitation belongs to another network".into());
        }
        let config = crate::client_contact::import_contact(
            node.resource_configuration()?,
            invitation.bootstrap(),
        )?;
        node.save_resource_configuration(&config)?;
        node.begin_rejoin_with_contact(material, Some(invitation))
            .await?;
        Ok(())
    }
}

impl NativeClient {
    pub async fn new_saved_manual_attempt(&self) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        let _operation = client_runtime.admission_operation.lock().await;
        client_runtime
            .begin_new_manual_attempt(&client_runtime.saved_admission_invitation().await?)
            .await
    }
    pub async fn approve(&self, request: &AdmissionRequest) -> Result<AdmissionStage, ClientError> {
        self.approve_with_mode(request, ApprovalMode::AllowReplay)
            .await
    }

    async fn approve_with_mode(
        &self,
        request: &AdmissionRequest,
        mode: ApprovalMode,
    ) -> Result<AdmissionStage, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        client_runtime
            .policy
            .update_membership(async |node| Ok(node.approve_admission(request, mode).await?.stage))
            .await
    }
    /// Resume the same durable SDK attempt. Complete is returned only after
    /// verified membership and the current admission secret have been saved.
    pub async fn request_admission(
        &self,
        invitation: &ClientInvitation,
    ) -> Result<AdmissionStage, ClientError> {
        let client_runtime = self.runtime();
        let _operation = client_runtime.admission_operation.lock().await;
        client_runtime.receive_admission(invitation, true).await
    }
    /// Receive the verified authorization without finishing secret delivery.
    /// Hosts can stop here and resume `request_admission` after reopening. This
    /// state is deliberately never reported as completed admission.
    pub async fn receive_authorization(
        &self,
        invitation: &ClientInvitation,
    ) -> Result<AdmissionStage, ClientError> {
        let client_runtime = self.runtime();
        let _operation = client_runtime.admission_operation.lock().await;
        client_runtime.receive_admission(invitation, false).await
    }

    /// Continue the selected request using the full invitation already saved
    /// by this client, including after closing and reopening the node.
    pub async fn continue_admission(
        &self,
        authorization_only: bool,
    ) -> Result<AdmissionStage, ClientError> {
        let client_runtime = self.runtime();
        let _operation = client_runtime.admission_operation.lock().await;
        client_runtime
            .receive_admission(
                &client_runtime.saved_admission_invitation().await?,
                !authorization_only,
            )
            .await
    }

    /// A queued host contact must not silently switch to a later request.
    pub(crate) async fn continue_admission_attempt(
        &self,
        request_id: [u8; 16],
    ) -> Result<AdmissionStage, ClientError> {
        use miocube_core::membership_view::AdmissionWork;
        let runtime = self.runtime();
        let _operation = runtime.admission_operation.lock().await;
        let invitation = {
            let node = runtime.node.lock().await;
            let read = runtime.read_membership(&node, ViewScope::Members).await?;
            if runtime.transport_stopped()
                || read
                    .view
                    .stage
                    .admission_work(read.status.admission_attempt, None)
                    != AdmissionWork::Contact(request_id)
            {
                return Err("admission attempt no longer active".into());
            }
            crate::client_contact::load_invitation(&node)?.ok_or("no saved admission invitation")?
        };
        runtime.receive_admission(&invitation, true).await
    }
}

impl NativeClientRuntime {
    async fn saved_admission_invitation(&self) -> Result<ClientInvitation, ClientError> {
        let node = self.node.lock().await;
        crate::client_contact::load_invitation(&node)?
            .ok_or_else(|| "no saved admission invitation".into())
    }

    pub(crate) async fn select_precode(
        node: &mut NativeNetwork,
        code: &Precode,
        invitation: &ClientInvitation,
        configuration: Option<&crate::resources::ResourceConfig>,
    ) -> Result<(), ClientError> {
        if invitation.code()?.as_ref() != Some(code) {
            return Err("precode does not match the selected invitation".into());
        }
        let binding = node.prepare_precode_completion(code).await?;
        if let Some(configuration) = configuration {
            node.save_resource_configuration(configuration)?;
        }
        if let Some(binding) = binding {
            crate::client_contact::stage_invitation(node, invitation)?;
            node.persist_join_binding(binding)?;
        } else {
            Self::save_selected_invitation(node, invitation)?;
        }
        Ok(())
    }

    fn save_selected_invitation(
        node: &NativeNetwork,
        invitation: &ClientInvitation,
    ) -> Result<(), ClientError> {
        let saved = crate::client_contact::load_invitation(node)?;
        if saved
            .as_ref()
            .map(ClientInvitation::encode)
            .transpose()?
            .as_deref()
            != Some(invitation.encode()?.as_slice())
        {
            let attempt_changed = saved
                .as_ref()
                .map(ClientInvitation::code)
                .transpose()?
                .flatten()
                != invitation.code()?;
            crate::client_contact::save_invitation(node, invitation)?;
            if attempt_changed {
                node.store.changes.publish();
            }
        }
        Ok(())
    }
    async fn receive_admission(
        &self,
        invitation: &ClientInvitation,
        save: bool,
    ) -> Result<AdmissionStage, ClientError> {
        let code = invitation.code()?;
        if let Some(code) = &code {
            self.policy
                .update_membership(async |node| {
                    Self::select_precode(node, code, invitation, None).await
                })
                .await?;
        } else {
            let node = self.node.lock().await;
            if node.membership_ended() {
                return Err("membership ended; start a new rejoin attempt".into());
            }
            if node.manual_request_declined().await? {
                return Err(crate::manual_admission::ManualAdmissionError::RequestDeclined.into());
            }
            let binding = node.join.ok_or("no saved admission attempt")?;
            if invitation.material()? != binding.invitation {
                return Err("invitation does not match the local request".into());
            }
            Self::save_selected_invitation(&node, invitation)?;
        }
        let connection = self
            .resources
            .connect_control(
                invitation.address.clone(),
                if code.is_some() {
                    PRECODE_REQUEST_ALPN
                } else {
                    ADMISSION_REQUEST_ALPN
                },
            )
            .await?;
        let result = self
            .policy
            .update_membership(async |node| {
                let exchange = if let Some(code) = &code {
                    node.request_precode_admission(&connection, code).await?
                } else {
                    node.request_manual_admission(&connection).await?
                };
                if let ManualExchange::Materials(delivery) = exchange
                    && save
                {
                    return Ok(node.complete_manual_admission(delivery).await?);
                }
                Ok(node.admission_stage())
            })
            .await;
        connection.close(0u32.into(), b"client admission ended");
        result
    }
}

impl NativeClient {
    /// Finite member business exchange through configured SDK admission and
    /// route selection. Diagnostics report the actual selected connection path.
    pub async fn ping(&self, address: EndpointAddr) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let queued = tokio::time::Instant::now();
        let contact = client_runtime
            .resources
            .dial_service(address, MemberService::Ping)
            .await?;
        let result = async {
            let (sent, received) = native_member_links::exchange_ping(&contact, |_| {}).await?;
            Ok::<_, ClientError>(json!({"reply": "PONG", "transport": contact.status(),
                "timing": {"queue_ms": (sent - queued).as_secs_f64() * 1000.0,
                    "response_ms": (received - sent).as_secs_f64() * 1000.0}}))
        }
        .await;
        contact.end_legacy(b"client ping ended");
        result
    }
    /// Hold a transport fault on the live member connection in a test fixture.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_hold_member_transport_paths(
        &self,
        peer: iroh::EndpointId,
        allowed: Vec<iroh::TransportAddr>,
        released: Arc<AtomicBool>,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        let (fusion, _) = runtime
            .resources
            .member_fusion
            .as_ref()
            .ok_or("member owner absent")?;
        let connection = fusion
            .reuse_until(peer, tokio::time::Instant::now() + Duration::from_secs(1))
            .await?
            .ok_or("member connection absent")?;
        fusion
            .test_hold_transport_paths(&connection, allowed, released)
            .await?;
        Ok(())
    }

    /// Exercise the provider's Ready check without local notification opt-in.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_notification_open(
        &self,
        target: iroh::EndpointAddr,
    ) -> Result<(), ClientError> {
        use crate::member_service::MemberService::NotificationsChannel;
        use miocube_core::notifications::NotificationsOpen;
        let runtime = self.runtime();
        let contact = runtime
            .resources
            .dial_service(target, NotificationsChannel)
            .await?;
        let (_transport, pair, request) = contact.channel(NotificationsChannel, None).await?;
        pair.open_notifications(&NotificationsOpen::new(request), None)
            .await?;
        Ok(())
    }

    /// Inspect the real selected connection in an owned transport fixture.
    #[cfg(feature = "nat-lab-test-hooks")]
    #[doc(hidden)]
    pub async fn test_member_connection(
        &self,
        peer: iroh::EndpointId,
    ) -> Result<iroh::endpoint::MemberConnection, ClientError> {
        let client_runtime = self.runtime();
        let (fusion, _) = client_runtime
            .resources
            .member_fusion
            .as_ref()
            .ok_or("member owner absent")?;
        fusion
            .reuse_until(peer, tokio::time::Instant::now() + Duration::from_secs(1))
            .await?
            .ok_or_else(|| "member connection absent".into())
    }

    /// Supply a candidate to an existing path fixture without opening a new business.
    #[cfg(feature = "nat-lab-test-hooks")]
    #[doc(hidden)]
    pub async fn test_learn_member_ip_candidates(
        &self,
        address: EndpointAddr,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        let (fusion, _) = runtime
            .resources
            .member_fusion
            .as_ref()
            .ok_or("member owner absent")?;
        fusion.learn_ip_candidates(address).await;
        Ok(())
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    #[doc(hidden)]
    pub fn test_member_dial_pending(&self, peer: iroh::EndpointId) -> bool {
        let client_runtime = self.runtime();
        client_runtime
            .resources
            .member_fusion
            .as_ref()
            .is_some_and(|(owner, _)| owner.test_member_dial_pending(peer))
    }
}

impl NativeClientRuntime {
    /// Stop this host's listener and handlers, close endpoint resources, then
    /// close the durable store. Identity and authorization remain on disk.
    pub(crate) async fn stop_transport(&self) -> Result<(), ClientError> {
        self.cancel.cancel();
        self.network_policy.stop(&self.resources).await;
        self.notifications.close().await;
        self.virtual_network.close().await;
        self.desktop_input.close().await;
        let listener = match self.listener.lock().await.take() {
            Some(listener) => listener.await,
            None => Ok(()),
        };
        self.removal_commits.close();
        self.removal_commits.wait().await;
        listener?;
        Ok(())
    }

    pub(crate) async fn retire_for_migration(&self) -> Result<(), ClientError> {
        self.notifications.close().await;
        #[cfg(not(target_arch = "wasm32"))]
        self.web_proxy.close_all().await;
        let terminal = self.terminal.close().await;
        let web = self.web.close().await;
        let forwarding = self.forwarding.close().await;
        self.desktop_stream.close().await;
        self.clipboard.close().await;
        self.files.close().await;
        let transport = self.stop_transport().await;
        terminal.and(web).and(forwarding).and(transport)
    }

    pub(crate) fn transport_stopped(&self) -> bool {
        self.cancel.is_cancelled()
    }

    async fn close(self) -> Result<(), ClientError> {
        self.notifications.close().await;
        #[cfg(not(target_arch = "wasm32"))]
        self.web_proxy.close_all().await;
        let terminal_stop = self.terminal.close().await;
        let web_stop = self.web.close().await;
        let forwarding_stop = self.forwarding.close().await;
        self.desktop_stream.close().await;
        let clipboard_stop = self.disable_clipboard().await;
        self.clipboard.close().await;
        self.files.close().await;
        // Stopping a Linux host is not an explicit change of its saved receiver.
        #[cfg(target_os = "linux")]
        self.policy.invalidate_file_receiver();
        #[cfg(not(target_os = "linux"))]
        let receiver_stop = self.policy.file_receiver_closed().await;
        let contacts_stop = if let Some(contacts) = &self.resources.member_contacts {
            match contacts.refresh_async().await {
                Ok(()) => contacts.flush_async().await,
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        let transport_stop = self.stop_transport().await;
        drop(self.replacement_qualification);
        Arc::try_unwrap(self.resources)
            .map_err(|_| "client resources still owned")?
            .close()
            .await;
        drop(self.policy);
        Arc::try_unwrap(self.node)
            .map_err(|_| "client node still owned")?
            .into_inner()
            .close()
            .await;
        transport_stop?;
        clipboard_stop?;
        web_stop?;
        forwarding_stop?;
        terminal_stop?;
        #[cfg(not(target_os = "linux"))]
        receiver_stop?;
        contacts_stop?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RecoverySaveConflict {
    #[error("节点已切换，未登记此次恢复卡导出。")]
    StaleOrigin,
    #[error("export the recovery card first")]
    DeliveryRequired,
}

#[derive(Serialize, Deserialize)]
struct RecoverySave {
    genesis: p2panda_core::Hash,
    exported: bool,
    saved: bool,
}

fn read_recovery_state(node: &NativeNetwork) -> Result<Option<RecoverySave>, ClientError> {
    let state = match std::fs::read(node.directory.join("client.recovery-save")) {
        Ok(bytes) => serde_json::from_slice::<RecoverySave>(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if state.genesis != node.anchor.genesis || state.saved && !state.exported {
        return Err("invalid recovery acknowledgment".into());
    }
    Ok(Some(state))
}
fn recovery_state(node: &NativeNetwork) -> Result<Option<RecoverySave>, ClientError> {
    if !node.directory.join("genesis.credential").exists() {
        return Ok(None);
    }
    Ok(Some(read_recovery_state(node)?.unwrap_or(RecoverySave {
        genesis: node.anchor.genesis,
        exported: false,
        saved: false,
    })))
}
fn save_recovery_state(node: &NativeNetwork, state: &RecoverySave) -> Result<(), ClientError> {
    crate::native_files::write_private_atomic(
        &node.directory.join("client.recovery-save"),
        &serde_json::to_vec(state)?,
    )?;
    Ok(())
}
pub(crate) fn record_received_credential(node: &NativeNetwork) -> Result<(), ClientError> {
    save_recovery_state(
        node,
        &RecoverySave {
            genesis: node.anchor.genesis,
            exported: true,
            saved: true,
        },
    )?;
    node.store.changes.publish();
    Ok(())
}
impl NativeClientRuntime {
    async fn invitation_material(&self) -> Result<[u8; 96], ClientError> {
        let node = self.node.lock().await;
        self.require_ready()?;
        Ok(node.manual_invitation()?.encode())
    }

    fn ordinary_invitation(&self, material: [u8; 96]) -> Result<ClientInvitation, ClientError> {
        let (address, bootstrap) = self.resources.invitation_contact()?;
        Ok(ClientInvitation::new(material, address, None, bootstrap)?)
    }

    fn pairing_delivery(
        &self,
        pairing: &PairingInfo,
        material: [u8; 96],
    ) -> Result<Arc<PairingDelivery>, ClientError> {
        let mut pending = self.pairing_deliveries.lock().unwrap();
        if let Some(delivery) = pending.get(&pairing.session_id()) {
            return Ok(delivery.clone());
        }
        // An unconfirmed invitation might already be installed. Never evict
        // it to admit another session and silently change its bytes on retry.
        if pending.len() >= 64 {
            return Err("too many pending pairing deliveries; retire a session first".into());
        }
        let delivery = Arc::new(PairingDelivery::new(
            pairing,
            self.ordinary_invitation(material)?,
        )?);
        pending.insert(pairing.session_id(), delivery.clone());
        Ok(delivery)
    }

    async fn send_invitation(
        &self,
        pairing: &PairingInfo,
        send: impl AsyncFnOnce(&ControlOwner, [u8; 96]) -> std::io::Result<()>,
    ) -> Result<(), ClientError> {
        let connection = self
            .resources
            .connect_control(
                pairing.address().clone(),
                crate::invitation_pairing::PAIRING_ALPN,
            )
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(30), async {
            send(&connection, self.invitation_material().await?).await?;
            Ok::<_, ClientError>(())
        })
        .await;
        connection.close(0u32.into(), b"invitation delivery ended");
        result??;
        Ok(())
    }
}

impl NativeClient {
    /// Host-generated ordinary invitation: retain the first encoding until
    /// SAVE. A refreshed pairing code can change only the receiver's routes.
    pub async fn deliver_pairing(&self, pairing: &PairingInfo) -> Result<(), ClientError> {
        let runtime = self.runtime();
        let material = runtime.invitation_material().await?;
        let delivery = runtime.pairing_delivery(pairing, material)?;
        delivery.invitation_for(pairing, material)?;
        runtime
            .send_invitation(pairing, async |connection, current| {
                delivery.send(connection, pairing, current).await
            })
            .await?;
        let mut pending = runtime.pairing_deliveries.lock().unwrap();
        if pending
            .get(&pairing.session_id())
            .is_some_and(|old| Arc::ptr_eq(old, &delivery))
        {
            pending.remove(&pairing.session_id());
        }
        Ok(())
    }

    /// Retire an abandoned session after stopping its sender. A timeout is
    /// not a reason to retire: the receiver may already have saved the bytes.
    pub fn retire_pairing_delivery(&self, session: EndpointId) -> bool {
        self.runtime()
            .pairing_deliveries
            .lock()
            .unwrap()
            .remove(&session)
            .is_some()
    }

    /// Deliver an explicit caller-owned payload, not a regenerated host invitation.
    pub async fn deliver_invitation(
        &self,
        pairing: &PairingInfo,
        invitation: &ClientInvitation,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        let material = invitation.material_bytes()?;
        if material != runtime.invitation_material().await? {
            return Err("invitation belongs to another network or contact".into());
        }
        runtime
            .send_invitation(pairing, async |connection, current| {
                if current != material {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                crate::invitation_pairing::deliver(
                    connection,
                    runtime.resources.endpoint().id(),
                    pairing,
                    invitation,
                )
                .await
            })
            .await
    }
}

impl NativeClientRuntime {
    pub(crate) fn require_active(&self) -> Result<(), ClientError> {
        if self.cancel.is_cancelled() {
            return Err("client network is no longer active".into());
        }
        Ok(())
    }

    pub(crate) fn require_ready(&self) -> Result<(), ClientError> {
        self.require_active()?;
        if !self.recovery_saved.load(Ordering::Acquire) {
            return Err("recovery card save confirmation required".into());
        }
        if !self.replacement_ready.load(Ordering::Acquire) {
            return Err(
                "restored node must verify current authorization before ordinary use".into(),
            );
        }
        Ok(())
    }
}

impl NativeClient {
    /// Capture the credential and its origin from one runtime before rendering.
    pub(crate) async fn prepare_recovery_export(
        &self,
    ) -> Result<(crate::recovery_card::RecoveryCard, RecoveryExportOrigin), ClientError> {
        let runtime = self.runtime();
        let card = Self::recovery_card_for_render(&runtime).await?;
        Ok((card, runtime.recovery_export_origin))
    }

    pub async fn prepare_recovery_file(
        &self,
        passphrase: &str,
    ) -> Result<(String, RecoveryExportOrigin), ClientError> {
        let (card, origin) = self.prepare_recovery_export().await?;
        let passphrase = zeroize::Zeroizing::new(passphrase.to_owned());
        let text = secret_job(move || Ok(card.export_encrypted(&passphrase)?)).await?;
        Ok((text, origin))
    }

    /// The file adapter calls this only after the final destination was written.
    pub async fn record_recovery_file_delivery(
        &self,
        origin: RecoveryExportOrigin,
    ) -> Result<(), ClientError> {
        let _transition = self.migration.transition.lock().await;
        let runtime = self.runtime();
        let node = runtime.node.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || runtime.record_recovery_file_delivery(&node, origin))
            .await?
    }
}

impl NativeClientRuntime {
    pub(crate) fn record_recovery_file_delivery(
        &self,
        node: &NativeNetwork,
        origin: RecoveryExportOrigin,
    ) -> Result<(), ClientError> {
        if origin != self.recovery_export_origin || self.cancel.is_cancelled() {
            return Err(RecoverySaveConflict::StaleOrigin.into());
        }
        recovery_state(node)?
            .ok_or("no genesis credential")?
            .record_export(node)
    }
}

impl RecoverySave {
    fn record_export(mut self, node: &NativeNetwork) -> Result<(), ClientError> {
        self.exported = true;
        save_recovery_state(node, &self)?;
        node.store.changes.publish();
        Ok(())
    }
}

impl NativeClient {
    /// Explicit secret-bearing return for a private save/print operation.
    /// Export does not acknowledge that the user saved the card.
    pub async fn export_recovery_card(
        &self,
        password: Option<&str>,
    ) -> Result<String, ClientError> {
        self.export_recovery_card_inner(password, None).await
    }
    /// A file host records export only after the private file is actually
    /// flushed. A failed file save cannot enable the later acknowledgment.
    pub async fn export_recovery_card_to(
        &self,
        path: impl AsRef<Path>,
        password: Option<&str>,
    ) -> Result<(), ClientError> {
        self.export_recovery_card_inner(password, Some(path.as_ref()))
            .await?;
        Ok(())
    }
    async fn export_recovery_card_inner(
        &self,
        password: Option<&str>,
        destination: Option<&Path>,
    ) -> Result<String, ClientError> {
        let (card, origin) = self.prepare_recovery_export().await?;
        let password = zeroize::Zeroizing::new(password.unwrap_or_default().to_owned());
        let destination = destination.map(Path::to_owned);
        let text = secret_job(move || {
            let text = card.export_encrypted(&password)?;
            if let Some(path) = destination {
                crate::native_network::write_private(&path, text.as_bytes())?;
                let parent = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                crate::native_files::sync_directory(parent)?;
            }
            Ok(text)
        })
        .await?;
        self.record_recovery_file_delivery(origin).await?;
        Ok(text)
    }

    /// Generates the recovery card text WITHOUT mutating `recovery_state.exported`.
    /// For deferred file delivery use [`Self::prepare_recovery_file`] so the final
    /// write is recorded against the runtime that rendered the card.
    pub async fn render_recovery_card(
        &self,
        password: Option<&str>,
    ) -> Result<String, ClientError> {
        Ok(self
            .prepare_recovery_file(password.unwrap_or_default())
            .await?
            .0)
    }

    /// Render a plaintext paper card in memory after explicit confirmation.
    pub async fn render_recovery_paper(
        &self,
        confirmation: crate::recovery_card::PlaintextPaperConfirmation,
    ) -> Result<zeroize::Zeroizing<String>, ClientError> {
        Ok(Self::recovery_card_for_render(&self.runtime())
            .await?
            .export_paper(confirmation))
    }

    async fn recovery_card_for_render(
        runtime: &NativeClientRuntime,
    ) -> Result<crate::recovery_card::RecoveryCard, ClientError> {
        let node = runtime.node.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let credential = node.saved_genesis_credential()?;
            let _ = recovery_state(&node)?.ok_or("no genesis credential")?;
            Ok(credential.recovery_card())
        })
        .await?
    }

    /// Records that the recovery card has been durably written by an external
    /// companion process, unlocking [`Self::acknowledge_recovery_saved`].
    pub async fn mark_recovery_exported(&self) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        let node = client_runtime.node.lock().await;
        recovery_state(&node)?
            .ok_or("no genesis credential")?
            .record_export(&node)
    }
    /// User confirmation only. No password or read-back test is required.
    /// Retrying this confirmation does not create a new network or credential.
    pub async fn acknowledge_recovery_saved(&self) -> Result<(), ClientError> {
        let _transition = self.migration.transition.lock().await;
        let client_runtime = self.runtime();
        let node = client_runtime.node.lock().await;
        let mut state = recovery_state(&node)?.ok_or("not a network creator")?;
        if !state.exported {
            return Err(RecoverySaveConflict::DeliveryRequired.into());
        }
        state.saved = true;
        save_recovery_state(&node, &state)?;
        client_runtime.recovery_saved.store(true, Ordering::Release);
        node.store.changes.publish();
        client_runtime.notify_service_sync();
        Ok(())
    }
}
// A bare NativeClient has no LocalApiServer generation task to push service
// edits. Use the same signed member exchange and its existing contact budget.
async fn sync_virtual_network_edits(
    members: native_member_services::MemberServices,
    policy: Arc<PolicyCommits>,
    removal_commits: tokio_util::task::TaskTracker,
) {
    use crate::service_protocol::MemberSyncMode;
    use futures_util::{StreamExt, stream};

    let (_, gate) = members
        .resources
        .member_fusion
        .as_ref()
        .expect("native client member owner");
    let mut retry = Vec::new();
    loop {
        if retry.is_empty() {
            members.virtual_network.signed_edit().await;
            retry = gate.member_contact_peers();
        }
        let (waiting, mut resets) = members.resources.background_contact_schedule();
        let (blocked, ready): (Vec<_>, Vec<_>) = retry
            .into_iter()
            .partition(|peer| waiting.contains_key(peer));
        if ready.is_empty() {
            retry = blocked;
            if retry.is_empty() {
                continue;
            }
            let at = retry.iter().filter_map(|peer| waiting[peer]).min();
            tokio::select! {
                _ = members.virtual_network.signed_edit() => retry = gate.member_contact_peers(),
                _ = tokio::time::sleep_until(at.unwrap_or_else(std::time::Instant::now).into()), if at.is_some() => {},
                _ = resets.changed() => {},
            }
            continue;
        }
        let failed = stream::iter(ready)
            .map(|peer| {
                let members = &members;
                let policy = &policy;
                let removal_commits = &removal_commits;
                async move {
                    let (_, gate) = members
                        .resources
                        .member_fusion
                        .as_ref()
                        .expect("native client member owner");
                    if !gate.member_contact_allowed(peer) {
                        return None;
                    }
                    let deadline = members.resources.contact_deadline();
                    let Ok((connection, attempt)) = members
                        .resources
                        .connect_data_attempt(
                            EndpointAddr::new(peer),
                            crate::service_policy::POLICY_ALPN,
                            ContactClass::Background,
                            deadline,
                        )
                        .await
                    else {
                        return Some(peer);
                    };
                    let result = crate::native_services::sync_member(
                        &connection,
                        policy,
                        MemberSyncMode::Full,
                        deadline.into(),
                        removal_commits,
                    )
                    .await;
                    connection.close(0u32.into(), b"virtual network policy exchange ended");
                    match result {
                        Ok(()) => {
                            attempt.succeeded();
                            None
                        }
                        Err(error) => {
                            attempt.failed(error.to_string());
                            Some(peer)
                        }
                    }
                }
            })
            .buffer_unordered(4)
            .filter_map(std::future::ready)
            .collect::<Vec<_>>()
            .await;
        retry = blocked;
        retry.extend(failed);
        if !retry.is_empty() {
            // Configuration errors may not allocate a budget entry.
            tokio::select! {
                _ = members.virtual_network.signed_edit() => retry = gate.member_contact_peers(),
                _ = tokio::time::sleep(Duration::from_millis(250)) => {},
            }
        }
    }
}

const STEADY_HEALTHY_SYNC_INTERVAL: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct MemberSyncEpoch {
    gate_revision: u64,
    store_revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PeerSyncState {
    last_synced_policy_rev: u64,
    last_synced_member_epoch: MemberSyncEpoch,
    last_sync_at: tokio::time::Instant,
    last_session_id: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MemberSyncAction {
    CheckRemoval(EndpointId),
    SyncPeer {
        peer: EndpointId,
        active_session_id: Option<usize>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RemovalCheckOutcome {
    /// Request completed on the wire (removed or confirmed not removed).
    Completed,
    /// Request was deferred by backoff or transport failure; keep pending.
    Deferred,
}

#[derive(Default)]
struct MemberSyncTracker {
    peers: BTreeMap<EndpointId, PeerSyncState>,
    check_removal: std::collections::BTreeSet<EndpointId>,
    prev_live_fused: BTreeMap<EndpointId, usize>,
    pending_wake_peers: std::collections::BTreeSet<EndpointId>,
    last_sync_all_gen: u64,
    last_service_sync_rev: u64,
    last_policy_peer: Option<EndpointId>,
    last_removal_peer: Option<EndpointId>,
}

impl MemberSyncTracker {
    fn reconcile_membership(&mut self, eligible: &std::collections::BTreeSet<EndpointId>) {
        self.peers.retain(|peer, _| eligible.contains(peer));
        self.check_removal.retain(|peer| eligible.contains(peer));
        self.prev_live_fused.retain(|peer, _| eligible.contains(peer));
        self.pending_wake_peers
            .retain(|peer| eligible.contains(peer));
    }

    fn observe_wakes(
        &mut self,
        wake_peers: std::collections::BTreeSet<EndpointId>,
        sync_all_gen: u64,
        eligible: &std::collections::BTreeSet<EndpointId>,
    ) {
        if sync_all_gen != self.last_sync_all_gen {
            self.last_sync_all_gen = sync_all_gen;
            self.pending_wake_peers.extend(eligible.iter().copied());
        }
        self.pending_wake_peers
            .extend(wake_peers.into_iter().filter(|peer| eligible.contains(peer)));
    }

    fn observe_service_sync(
        &mut self,
        service_sync_rev: u64,
        eligible: &std::collections::BTreeSet<EndpointId>,
    ) {
        if service_sync_rev != self.last_service_sync_rev {
            self.last_service_sync_rev = service_sync_rev;
            self.pending_wake_peers.extend(eligible.iter().copied());
        }
    }

    fn needs_network_policy_sync(
        &self,
        peer: EndpointId,
        policy_rev: u64,
        now: tokio::time::Instant,
        active_session_id: Option<usize>,
    ) -> bool {
        let Some(stable_id) = active_session_id else {
            return true;
        };
        match self.peers.get(&peer) {
            None => true,
            Some(state) => {
                state.last_session_id != Some(stable_id)
                    || state.last_synced_policy_rev != policy_rev
                    || now.saturating_duration_since(state.last_sync_at)
                        >= STEADY_HEALTHY_SYNC_INTERVAL
            }
        }
    }

    fn observe_live_sessions(
        &mut self,
        live_fused: &BTreeMap<EndpointId, usize>,
        eligible: &std::collections::BTreeSet<EndpointId>,
    ) {
        for &peer in self.prev_live_fused.keys() {
            if eligible.contains(&peer) && !live_fused.contains_key(&peer) {
                self.check_removal.insert(peer);
            }
        }
        for (&peer, &stable_id) in live_fused {
            if eligible.contains(&peer) {
                self.check_removal.remove(&peer);
                if self.prev_live_fused.get(&peer) != Some(&stable_id) {
                    self.pending_wake_peers.insert(peer);
                }
            }
        }
        self.prev_live_fused = live_fused.clone();
    }

    fn mark_check_removal(&mut self, peer: EndpointId) {
        self.check_removal.insert(peer);
    }

    fn finish_removal_check(&mut self, peer: EndpointId, outcome: RemovalCheckOutcome) {
        if outcome == RemovalCheckOutcome::Completed {
            self.check_removal.remove(&peer);
        }
    }

    fn record_sync_success(
        &mut self,
        peer: EndpointId,
        policy_rev: u64,
        member_epoch: MemberSyncEpoch,
        now: tokio::time::Instant,
        active_session_id: Option<usize>,
    ) {
        self.pending_wake_peers.remove(&peer);
        self.peers.insert(
            peer,
            PeerSyncState {
                last_synced_policy_rev: policy_rev,
                last_synced_member_epoch: member_epoch,
                last_sync_at: now,
                last_session_id: active_session_id,
            },
        );
    }

    fn is_peer_sync_due(
        &self,
        peer: EndpointId,
        live_session: Option<usize>,
        policy_rev: u64,
        member_epoch: MemberSyncEpoch,
        now: tokio::time::Instant,
        offline_backed_off: bool,
    ) -> bool {
        if self.pending_wake_peers.contains(&peer) {
            return live_session.is_some() || !offline_backed_off;
        }
        match live_session {
            Some(stable_id) => match self.peers.get(&peer) {
                None => true,
                Some(state) => {
                    state.last_session_id != Some(stable_id)
                        || state.last_synced_policy_rev != policy_rev
                        || state.last_synced_member_epoch != member_epoch
                        || now.saturating_duration_since(state.last_sync_at)
                            >= STEADY_HEALTHY_SYNC_INTERVAL
                }
            },
            None => !offline_backed_off,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn next_action(
        &mut self,
        eligible: &std::collections::BTreeSet<EndpointId>,
        live_fused: &BTreeMap<EndpointId, usize>,
        policy_rev: u64,
        member_epoch: MemberSyncEpoch,
        now: tokio::time::Instant,
        mut is_offline_backed_off: impl FnMut(EndpointId) -> bool,
        mut is_recovery_ready: impl FnMut(EndpointId) -> bool,
    ) -> Option<MemberSyncAction> {
        use crate::service_protocol::next_member_sync_peer;

        // Priority 1: check_removal runs BEFORE sync_policy_with_peer using
        // Recovery class so Background backoff never starves removal detection.
        let removal_candidates = self
            .check_removal
            .iter()
            .copied()
            .filter(|peer| eligible.contains(peer) && is_recovery_ready(*peer));
        if let Some(peer) = next_member_sync_peer(removal_candidates, self.last_removal_peer) {
            self.last_removal_peer = Some(peer);
            return Some(MemberSyncAction::CheckRemoval(peer));
        }

        // Priority 2: event-driven policy & management sync.
        let sync_candidates = eligible.iter().copied().filter(|&peer| {
            let live_session = live_fused.get(&peer).copied();
            if self.check_removal.contains(&peer) && live_session.is_none() {
                return false;
            }
            self.is_peer_sync_due(
                peer,
                live_session,
                policy_rev,
                member_epoch,
                now,
                is_offline_backed_off(peer),
            )
        });
        let peer = next_member_sync_peer(sync_candidates, self.last_policy_peer)?;
        self.last_policy_peer = Some(peer);
        Some(MemberSyncAction::SyncPeer {
            peer,
            active_session_id: live_fused.get(&peer).copied(),
        })
    }
}

fn is_physical_uplink_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                return false;
            }
            // Exclude MioCube's virtual network IPv4 overlay (100.64.0.0/10).
            let [a, b, _, _] = v4.octets();
            !(a == 100 && (64..=127).contains(&b))
        }
        std::net::IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_unicast_link_local()
                && !v6.is_unique_local()
        }
    }
}

fn physical_uplink_fingerprint(
    addr: &iroh::EndpointAddr,
) -> std::collections::BTreeSet<std::net::IpAddr> {
    addr.ip_addrs()
        .map(std::net::SocketAddr::ip)
        .filter(|ip| is_physical_uplink_ip(*ip))
        .collect()
}

fn physical_uplink_changed(
    previous: &std::collections::BTreeSet<std::net::IpAddr>,
    current: &std::collections::BTreeSet<std::net::IpAddr>,
) -> bool {
    previous != current && !current.is_empty()
}

fn is_timeout_cause(cause: &str) -> bool {
    let lower = cause.to_ascii_lowercase();
    lower.contains("timed out")
        || lower.contains("deadline exceeded")
        || lower.contains("deadline expired")
        || lower.contains("already in flight")
        || lower.contains("cancelled")
}

fn is_rejection_cause(cause: &str) -> bool {
    if is_timeout_cause(cause) {
        return false;
    }
    let lower = cause.to_ascii_lowercase();
    lower.contains("identity or admission rejected")
        || lower.contains("permission denied")
        || lower.contains("application closed")
        || lower.contains("no currently permitted data path")
        || lower.contains("rejected")
        || lower.contains("admission")
}

fn is_policy_rejection_requiring_removal_check(
    error: &crate::resources::ResourceContactError,
) -> bool {
    use crate::{
        connection_coordinator::ConnectError,
        resources::ResourceContactError,
    };
    match error {
        ResourceContactError::PathBudget(ConnectError::IdentityOrAdmissionRejected) => true,
        ResourceContactError::PathBudget(
            ConnectError::DeadlineExceeded
            | ConnectError::Cancelled
            | ConnectError::PathDeferred { .. }
            | ConnectError::LocalNatBudget(_),
        ) => false,
        ResourceContactError::PathBudget(_) => true,
        ResourceContactError::Configuration(_) => false,
        ResourceContactError::TemporarilyUnreachable { cause, .. } => {
            cause.as_deref().is_some_and(is_rejection_cause)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_member_management(
    members: native_member_services::MemberServices,
    policy: Arc<PolicyCommits>,
    resources: Arc<crate::resources::ResourceEndpoint>,
    gate: crate::admission_gate::AdmissionGate,
    recovery_saved: Arc<AtomicBool>,
    replacement_ready: Arc<AtomicBool>,
    removal_commits: tokio_util::task::TaskTracker,
    network_policy: Arc<crate::native_network_policy::NetworkPolicyRuntime>,
    service_sync_notify: Arc<Notify>,
    auto_service_sync: Arc<std::sync::atomic::AtomicUsize>,
) {
    use crate::{resources::ContactClass, service_protocol::MemberSyncMode};
    let interval = Duration::from_millis(resources.maintenance_policy().exploration_interval_ms);
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut relay_upgrade_nudge = tokio::time::interval(Duration::from_secs(30));
    relay_upgrade_nudge.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut store_changes = members.node.lock().await.store.changes.subscribe();
    let mut background_wake = resources.subscribe_background_wake();
    let mut tracker = MemberSyncTracker::default();
    let mut departure_last = None;
    let mut revision = None;
    let mut eligible = std::collections::BTreeSet::new();
    let mut service_sync_rev: u64 = 0;
    let mut attempted_in_burst = std::collections::BTreeSet::new();
    let mut immediate_retry = false;
    let mut cold_start_gated = false;
    loop {
        if immediate_retry {
            immediate_retry = false;
        } else {
            attempted_in_burst.clear();
            let retry_delay = resources
                .next_background_retry_delay(&tracker.pending_wake_peers)
                .map(|d| d + Duration::from_millis(20));
            let has_daemon_service_sync = auto_service_sync.load(Ordering::Acquire) > 0;
            tokio::select! {
                _ = ticks.tick() => {
                    resources.nudge_relay_only_data_upgrades().await;
                }
                _ = relay_upgrade_nudge.tick() => {
                    resources.nudge_relay_only_data_upgrades().await;
                }
                _ = tokio::time::sleep(retry_delay.unwrap_or(Duration::from_secs(3600))), if retry_delay.is_some() => {}
                _ = service_sync_notify.notified(), if has_daemon_service_sync => {
                    service_sync_rev = service_sync_rev.wrapping_add(1);
                    if members.files.has_external_backend()
                        && let Err(error) = policy.refresh_external_file_receiver().await
                    {
                        tracing::warn!(%error, "could not publish live Files availability");
                    }
                }
                changed = store_changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                changed = background_wake.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
        if !recovery_saved.load(Ordering::Acquire) || !replacement_ready.load(Ordering::Acquire) {
            continue;
        }
        if let Some((current, peers)) = gate.member_contact_snapshot(revision) {
            revision = Some(current);
            eligible = peers;
            tracker.reconcile_membership(&eligible);
        }
        if eligible.is_empty() {
            let _ = crate::native_device_management::deliver_departure(
                &members.node,
                &resources,
                &mut departure_last,
            )
            .await;
            continue;
        }
        if !cold_start_gated {
            cold_start_gated = true;
            resources
                .wait_cold_start_background_readiness(&eligible)
                .await;
        }
        let (wake_peers, sync_all_gen) = resources.take_sync_wake_state();
        tracker.observe_wakes(wake_peers, sync_all_gen, &eligible);
        let full_mode = auto_service_sync.load(Ordering::Acquire) > 0;
        if full_mode {
            tracker.observe_service_sync(service_sync_rev, &eligible);
        }

        let live_fused: BTreeMap<EndpointId, usize> = gate
            .live_member_connections()
            .into_iter()
            .filter(|connection| connection.alpn() == crate::native_network::FUSED_MEMBER_ALPN)
            .map(|connection| (connection.remote_id(), connection.stable_id()))
            .collect();
        tracker.observe_live_sessions(&live_fused, &eligible);

        let (net_policy, signed_policy) = network_policy.current_policy_and_signed().await;
        let current_policy_rev = signed_policy
            .as_ref()
            .map_or(net_policy.revision, |signed| signed.revision);
        let store_rev = store_changes.borrow_and_update().revision;
        let gate_rev = revision.unwrap_or(0);
        let current_member_epoch = MemberSyncEpoch {
            gate_revision: gate_rev,
            store_revision: store_rev,
        };
        let now = tokio::time::Instant::now();
        let remaining_in_burst: std::collections::BTreeSet<EndpointId> = eligible
            .difference(&attempted_in_burst)
            .copied()
            .collect();

        let Some(action) = tracker.next_action(
            &remaining_in_burst,
            &live_fused,
            current_policy_rev,
            current_member_epoch,
            now,
            |peer| resources.offline_backed_off(peer),
            |peer| resources.contact_ready(peer, ContactClass::Recovery),
        ) else {
            continue;
        };

        match action {
            MemberSyncAction::CheckRemoval(peer) => {
                attempted_in_burst.insert(peer);
                immediate_retry = true;
                let result = crate::native_device_management::receive_removal_notice(
                    members.node.clone(),
                    members.policies.clone(),
                    members.files.clone(),
                    &resources,
                    iroh::EndpointAddr::new(peer),
                    ContactClass::Recovery,
                    &removal_commits,
                )
                .await;
                let outcome = match result {
                    Ok(_) => RemovalCheckOutcome::Completed,
                    Err(_) => RemovalCheckOutcome::Deferred,
                };
                tracker.finish_removal_check(peer, outcome);
            }
            MemberSyncAction::SyncPeer {
                peer,
                active_session_id,
            } => {
                attempted_in_burst.insert(peer);
                immediate_retry = full_mode;
                let policy_sync_result = if tracker.needs_network_policy_sync(
                    peer,
                    current_policy_rev,
                    now,
                    active_session_id,
                ) {
                    crate::native_network_policy::sync_policy_with_peer(
                        peer,
                        &members.node,
                        &resources,
                        &network_policy,
                        None,
                        ContactClass::Background,
                    )
                    .await
                } else {
                    Ok(false)
                };
                if policy_sync_result.is_err()
                    || !resources.contact_ready(peer, ContactClass::Background)
                {
                    if resources
                        .last_contact_cause(peer, ContactClass::Background)
                        .as_deref()
                        .is_some_and(is_rejection_cause)
                    {
                        tracker.mark_check_removal(peer);
                        if resources.contact_ready(peer, ContactClass::Recovery) {
                            attempted_in_burst.remove(&peer);
                        }
                    }
                    continue;
                }
                let deadline = resources.contact_deadline();
                let (connection, attempt) = match resources
                    .connect_data_attempt(
                        iroh::EndpointAddr::new(peer),
                        crate::service_policy::POLICY_ALPN,
                        ContactClass::Background,
                        deadline,
                    )
                    .await
                {
                    Ok(pair) => pair,
                    Err(error) => {
                        if is_policy_rejection_requiring_removal_check(&error) {
                            tracker.mark_check_removal(peer);
                            if resources.contact_ready(peer, ContactClass::Recovery) {
                                attempted_in_burst.remove(&peer);
                            }
                        }
                        continue;
                    }
                };
                // Keep transport expiry outside the durable management transaction.
                // Use Full mode when LocalApiServer is attached so management +
                // service rules/capabilities/guests converge without a duplicate
                // LocalApiServer dial loop, and fall back to Management if Full
                // service validation fails so rejected service rules never block
                // membership/strong-removal convergence.
                let primary_mode = if full_mode {
                    MemberSyncMode::Full
                } else {
                    MemberSyncMode::Management
                };
                let mut result = crate::native_services::sync_member(
                    &connection,
                    &policy,
                    primary_mode,
                    deadline.into(),
                    &removal_commits,
                )
                .await;
                connection.close(0u32.into(), b"member management exchange ended");
                if result.is_err() && primary_mode == MemberSyncMode::Full {
                    if let Ok(fallback_conn) = resources
                        .connect_until(
                            iroh::EndpointAddr::new(peer),
                            crate::service_policy::POLICY_ALPN,
                            deadline,
                        )
                        .await
                    {
                        let fallback_res = crate::native_services::sync_member(
                            &fallback_conn,
                            &policy,
                            MemberSyncMode::Management,
                            deadline.into(),
                            &removal_commits,
                        )
                        .await;
                        fallback_conn.close(0u32.into(), b"member management fallback ended");
                        if fallback_res.is_ok() {
                            result = Ok(());
                        }
                    }
                }
                match result {
                    Ok(()) => {
                        attempt.succeeded();
                        let synced_policy_rev = if matches!(policy_sync_result, Ok(true)) {
                            let (net_policy, signed_policy) =
                                network_policy.current_policy_and_signed().await;
                            signed_policy
                                .as_ref()
                                .map_or(net_policy.revision, |signed| signed.revision)
                        } else {
                            current_policy_rev
                        };
                        let synced_gate_rev =
                            if let Some((updated_rev, updated_peers)) =
                                gate.member_contact_snapshot(revision)
                            {
                                revision = Some(updated_rev);
                                eligible = updated_peers;
                                tracker.reconcile_membership(&eligible);
                                updated_rev
                            } else {
                                gate_rev
                            };
                        let synced_store_rev = store_changes.borrow().revision;
                        tracker.record_sync_success(
                            peer,
                            synced_policy_rev,
                            MemberSyncEpoch {
                                gate_revision: synced_gate_rev,
                                store_revision: synced_store_rev,
                            },
                            tokio::time::Instant::now(),
                            active_session_id,
                        );
                    }
                    Err(error) => {
                        let message = error.to_string();
                        attempt.failed(message.clone());
                        if !is_timeout_cause(&message) {
                            tracker.mark_check_removal(peer);
                            if resources.contact_ready(peer, ContactClass::Recovery) {
                                attempted_in_burst.remove(&peer);
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn admission_receipts(
    node: Arc<Mutex<NativeNetwork>>,
    resources: Arc<ResourceEndpoint>,
    recovery_saved: Arc<AtomicBool>,
    replacement_ready: Arc<AtomicBool>,
) {
    let mut changes = node.lock().await.store.changes.subscribe();
    loop {
        let mut retry = false;
        if recovery_saved.load(Ordering::Acquire) && replacement_ready.load(Ordering::Acquire) {
            let pending = node.lock().await.store.pending_admission_receipts().await;
            match pending {
                Ok(pending) => {
                    for (receipt, contact) in pending {
                        let pending = PendingAdmissionReceipt {
                            receipt: receipt.encode().to_vec(),
                            contact,
                        };
                        retry |= resume_admission_receipt(&node, &resources, &pending)
                            .await
                            .is_err();
                    }
                }
                Err(_) => retry = true,
            }
        }
        if retry {
            tokio::time::sleep(Duration::from_secs(2)).await;
        } else if changes.changed().await.is_err() {
            break;
        }
    }
}

async fn receipt_material(
    node: &Mutex<NativeNetwork>,
    pending: &PendingAdmissionReceipt,
) -> Result<
    Option<(
        crate::admission_proof::AdmissionScope,
        crate::admission_proof::AdmissionSecret,
    )>,
    ClientError,
> {
    let node = node.lock().await;
    if !pending.eligible(node.node_key.verifying_key(), &node.store.authorization())? {
        node.store
            .settle_admission_receipt(pending.decode()?)
            .await?;
        return Ok(None);
    }
    let secret = node.secret.clone().ok_or("awaiting admission credential")?;
    Ok(Some((node.scope.clone(), secret)))
}

async fn resume_admission_receipt(
    node: &Mutex<NativeNetwork>,
    resources: &ResourceEndpoint,
    pending: &PendingAdmissionReceipt,
) -> Result<(), ClientError> {
    if receipt_material(node, pending).await?.is_none() {
        return Ok(());
    }
    let receipt = pending.decode()?;
    let (connection, attempt) = match resources
        .connect_control_attempt(
            pending.contact.clone(),
            ADMISSION_RECEIPT_ALPN,
            ContactClass::Background,
        )
        .await
    {
        Ok(contact) => contact,
        Err(error) => {
            #[cfg(feature = "replica-test-hooks")]
            if matches!(
                error,
                crate::resources::ResourceContactError::PathBudget(
                    crate::connection_coordinator::ConnectError::DeadlineExceeded
                )
            ) {
                node.lock()
                    .await
                    .store
                    .observe(crate::management_store::RecordCheckpoint::AdmissionReceiptTimedOut);
            }
            return Err(error.into());
        }
    };
    let material = receipt_material(node, pending).await;
    let result = match material {
        Ok(Some((scope, secret))) => {
            crate::manual_admission::submit_admission_receipt(&connection, receipt, &scope, &secret)
                .await
                .map_err(ClientError::from)
        }
        Ok(None) => {
            connection.close(0u32.into(), b"admission authorization changed");
            return Ok(());
        }
        Err(error) => Err(error),
    };
    connection.close(0u32.into(), b"admission receipt ended");
    if let Err(error) = result {
        attempt.failed(error.to_string());
        return Err(error);
    }
    attempt.succeeded();
    let node = node.lock().await;
    node.store.settle_admission_receipt(receipt).await?;
    #[cfg(feature = "replica-test-hooks")]
    node.store
        .observe(crate::management_store::RecordCheckpoint::AdmissionReceiptSettled);
    Ok(())
}

async fn serve_admission(
    connection: ControlOwner,
    node: Arc<Mutex<NativeNetwork>>,
    policy: Arc<PolicyCommits>,
) -> Result<(), ClientError> {
    let precode = connection.alpn() == PRECODE_REQUEST_ALPN;
    let result = crate::manual_admission::serve_shared_admission(&node, &connection, precode).await;
    // Admission can save membership before secret delivery ends. Publish that
    // same verified view to an already enabled service on either outcome.
    policy.refresh_access().await?;
    if let Err(error) = result {
        connection.close(0u32.into(), b"client admission failed");
        return Err(error.into());
    }
    connection.revocation_handle().closed().await;
    Ok(())
}

pub(crate) fn path_status(connection: &Connection) -> Value {
    json!({"peer": connection.remote_id().to_string(), "connection": connection.stable_id(),
        "paths": connection.paths().iter().map(|path| json!({"remote": path.remote_addr(),
            "local": format!("{:?}", path.local_addr()), "selected": path.is_selected(),
            "tx_bytes": path.stats().udp_tx.bytes, "rx_bytes": path.stats().udp_rx.bytes})).collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_member_services::datagram_scheduler::{
        DatagramScheduler,
        test_support::{Attempts, MockSink, frame, next},
    };
    use crate::resources::ResourceConfig;
    use std::net::Ipv6Addr;

    #[tokio::test]
    async fn opening_the_ordinary_invitation_twice_never_issues_a_precode() {
        let work = tempfile::tempdir().unwrap();
        let client = crate::native_pairing::test_delivery::issuer(&work.path().join("admin"))
            .await
            .unwrap();
        let pool = client.runtime().node.lock().await.store.pool.clone();
        for _ in 0..2 {
            let link = client.invitation().await.unwrap();
            let decoded = ClientInvitation::decode(link.text().unwrap().as_bytes()).unwrap();
            assert!(decoded.code().unwrap().is_none());
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM precodes")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        let code = client
            .issue_precode(crate::service_policy::now() + 3600, Some(1))
            .await
            .unwrap();
        assert!(code.code().unwrap().is_some());
        let (count, uses): (i64, i64) =
            sqlx::query_as("SELECT count(*), max(max_uses) FROM precodes")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((count, uses), (1, 1));
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn wifi_selection_cannot_follow_an_identical_prefix_to_another_network() {
        use std::{
            cell::Cell,
            task::{Context, Waker},
        };
        let epoch = Cell::new(1);
        let read = || epoch.get();
        let selected = WifiSelection::observe(1, 1);
        assert_eq!(WifiSelection::observe(1, 2), None);
        let node = Mutex::new(Vec::new());
        let announce = async |swap: bool| {
            let pin = read();
            if swap {
                epoch.set(pin + 1);
            }
            node.lock().await.push(("192.168.1.0/24", pin));
            Ok(())
        };
        assert!(
            WifiSelection::publish(None, read, &node, announce(false))
                .await
                .is_err()
        );
        let write = node.lock().await;
        let mut queued = std::pin::pin!(WifiSelection::publish(
            selected,
            read,
            &node,
            announce(false)
        ));
        assert!(
            queued
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        epoch.set(2);
        drop(write);
        assert!(queued.await.is_err());
        let current = WifiSelection::observe(2, 2);
        assert!(
            WifiSelection::publish(current, read, &node, announce(true))
                .await
                .is_err()
        );
        assert!(node.lock().await.is_empty());
        let fresh = WifiSelection::observe(3, 3);
        WifiSelection::publish(fresh, read, &node, announce(false))
            .await
            .unwrap();
        assert_eq!(*node.lock().await, [("192.168.1.0/24", 3)]);
    }

    #[tokio::test]
    async fn device_alias_migrates_legacy_names_and_persists_the_user_choice() {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("node");
        let node = NativeNetwork::create(&path).await.unwrap();
        let id = node.node_key.verifying_key();
        let mut legacy = node.device_naming.names.clone();
        legacy.set_local(&node.node_key, "Main").unwrap();
        std::fs::write(
            path.join(crate::native_network::DEVICE_NAMES),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        node.close().await;

        let mut node = NativeNetwork::open(&path).await.unwrap();
        assert!(!node.device_naming.has_alias());
        node.refresh_system_device_name(Some("LAPTOP")).unwrap();
        assert_eq!(node.device_naming.names.name(id), Some("LAPTOP"));
        let advertised = node.device_naming.names.clone();
        node.set_device_alias(&DeviceAlias::new("LAPTOP").unwrap())
            .unwrap();
        assert_eq!(node.device_naming.names, advertised);
        node.close().await;

        let mut node = NativeNetwork::open(&path).await.unwrap();
        assert!(node.device_naming.has_alias());
        node.refresh_system_device_name(Some("LAPTOP-NEW")).unwrap();
        assert_eq!(node.device_naming.names.name(id), Some("LAPTOP"));
        assert!(node.use_system_device_name(" ").is_err());
        assert!(node.device_naming.has_alias());
        node.use_system_device_name("LAPTOP-NEW").unwrap();
        node.close().await;

        let mut node = NativeNetwork::open(&path).await.unwrap();
        assert!(!node.device_naming.has_alias());
        node.refresh_system_device_name(None).unwrap();
        assert_eq!(node.device_naming.names.name(id), Some("LAPTOP-NEW"));
        node.refresh_system_device_name(Some("LAPTOP-FINAL"))
            .unwrap();
        assert_eq!(node.device_naming.names.name(id), Some("LAPTOP-FINAL"));
        node.close().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn files_survive_restart_but_disable_and_default_deny_stick() {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("node");
        let inbox = work.path().join("inbox");
        let resources = ResourceConfig {
            replacement: Some(Vec::new()),
            lan_discovery: crate::resources::LanDiscovery::Disabled,
            ..Default::default()
        };
        let client = NativeClient::create_with_resources(&path, Ipv4Addr::LOCALHOST, resources)
            .await
            .unwrap();
        client
            .export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        client.acknowledge_recovery_saved().await.unwrap();
        assert!(!client.runtime().files.enabled());
        for protocol in [
            crate::forwarding::Protocol::Tcp,
            crate::forwarding::Protocol::Udp,
        ] {
            assert!(!client.runtime().forwarding.provider_enabled(protocol));
        }
        std::fs::create_dir(&inbox).unwrap();
        client
            .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(inbox.clone()))
            .await
            .unwrap();
        assert!(!client.files_enabled());
        client.enable_files(&inbox).await.unwrap();
        let identity = client.status().await.node.node_id;
        client.close().await.unwrap();
        std::fs::remove_dir(&inbox).unwrap();
        for obstruction in [None, Some(b"keep this file".as_slice())] {
            if let Some(contents) = obstruction {
                std::fs::write(&inbox, contents).unwrap();
            }
            let client = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
                .await
                .unwrap();
            assert_eq!(client.status().await.node.node_id, identity);
            assert!(!client.files_enabled());
            assert_eq!(
                client.file_receive_folder().unwrap().0,
                FileReceiveFolder::ChosenDirectory(inbox.clone())
            );
            client.close().await.unwrap();
            if let Some(contents) = obstruction {
                assert_eq!(std::fs::read(&inbox).unwrap(), contents);
                std::fs::remove_file(&inbox).unwrap();
            } else {
                assert!(!inbox.exists());
            }
        }
        std::fs::create_dir(&inbox).unwrap();
        let client = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(client.runtime().files.enabled());
        client.enable_preferred_files().await.unwrap();
        client.enable_files(&inbox).await.unwrap();
        let conflict = client.enable_files(work.path()).await.unwrap_err();
        assert_eq!(
            conflict.downcast_ref::<crate::file_transfer::FileError>(),
            Some(&crate::file_transfer::FileError::Busy)
        );
        assert_eq!(
            client.file_receive_folder().unwrap().1,
            inbox.canonicalize().unwrap()
        );
        client.disable_files().await.unwrap();
        client.close().await.unwrap();
        let client = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(!client.runtime().files.enabled());
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn device_alias_reaches_the_same_pending_request_and_member() {
        let work = tempfile::tempdir().unwrap();
        let resources = ResourceConfig {
            replacement: Some(Vec::new()),
            lan_discovery: crate::resources::LanDiscovery::Disabled,
            ..Default::default()
        };
        let provider = NativeClient::create_with_resources(
            work.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let shared = provider.invitation().await.unwrap().text().unwrap();
        assert!(shared.starts_with(crate::client_invitation::LINK));
        let invitation = ClientInvitation::decode(shared.as_bytes()).unwrap();
        let path = work.path().join("applicant");
        let applicant = NativeHostCapabilities::default()
            .join(
                &path,
                &invitation,
                Ipv4Addr::LOCALHOST,
                resources,
                Some(&DeviceAlias::new("Laptop before approval").unwrap()),
            )
            .await
            .unwrap();
        let id = applicant.status().await.node.node_id;
        assert_ne!(id, provider.status().await.node.node_id);
        assert_eq!(
            applicant.request_admission(&invitation).await.unwrap(),
            AdmissionStage::AwaitingApproval
        );
        let requests = provider.requests_with_display_names().await.unwrap();
        let [(request, name)] = requests.as_slice() else {
            panic!("expected one pending request")
        };
        assert_eq!(request.applicant, id);
        assert_eq!(name.as_deref(), Some("Laptop before approval"));
        let before = provider.state_snapshot().await.unwrap();
        assert!(!before.status.member_display_names.contains_key(&id));
        assert_eq!(before.admission_display_names.get(&id), name.as_ref());

        applicant
            .set_device_display_name("Laptop renamed")
            .await
            .unwrap();
        applicant.close().await.unwrap();
        let applicant = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(applicant.status().await.has_device_alias);
        let mut obsolete = request.request_id;
        obsolete[0] ^= 1;
        assert!(
            applicant
                .continue_admission_attempt(obsolete)
                .await
                .is_err()
        );
        assert_eq!(
            applicant
                .continue_admission_attempt(request.request_id)
                .await
                .unwrap(),
            AdmissionStage::AwaitingApproval
        );
        assert_eq!(
            provider.requests_with_display_names().await.unwrap(),
            vec![(request.clone(), Some("Laptop renamed".into()))]
        );
        let renamed = provider.membership_view(ViewScope::Host).await.unwrap();
        assert_ne!(before.cursor, renamed.view.cursor);
        let [row] = renamed.view.pending_admissions.as_slice() else {
            panic!("renaming must not create another request");
        };
        assert_eq!(row.request_id, request.request_id);
        assert_eq!(row.applicant, id);
        assert_eq!(row.display_name.as_deref(), Some("Laptop renamed"));
        provider.approve(request).await.unwrap();
        assert_eq!(
            applicant.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        assert_eq!(
            provider
                .status()
                .await
                .member_display_names
                .get(&id)
                .map(String::as_str),
            Some("Laptop renamed")
        );
        applicant.close().await.unwrap();
        provider.close().await.unwrap();
    }

    #[tokio::test]
    async fn recent_admission_history_leaves_older_pending_requests_actionable() {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("provider");
        let resources = ResourceConfig {
            replacement: Some(Vec::new()),
            ..Default::default()
        };
        let provider = NativeClient::create_with_resources(&path, Ipv4Addr::LOCALHOST, resources)
            .await
            .unwrap();
        provider
            .export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let applicant = p2panda_core::SigningKey::generate().verifying_key();
        let attempts: Vec<_> = (0..130)
            .map(|number| AdmissionRequest {
                applicant,
                request_id: u128::to_be_bytes(number),
            })
            .collect();
        // The fixture populates the provider's authenticated-receipt ledger.
        // The browser suite also exercises actual provider/applicant exchanges.
        {
            let runtime = provider.runtime();
            let node = runtime.node.lock().await;
            for request in &attempts {
                node.store.record_admission_request(request).await.unwrap();
            }
            node.store
                .record_admission_request(&attempts[0])
                .await
                .unwrap();
        }
        provider.close().await.unwrap();
        let provider = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let history = provider.admission_history().await.unwrap();
        assert_eq!(history.len(), 128);
        assert_eq!(
            history.first().unwrap().request_id,
            attempts[129].request_id
        );
        assert_eq!(history.last().unwrap().request_id, attempts[2].request_id);
        assert_eq!(provider.requests().await.unwrap(), attempts);
        provider.reject(&attempts[0]).await.unwrap();
        assert!(provider.approve(&attempts[0]).await.is_err());
        assert_eq!(
            provider.approve(&attempts[1]).await.unwrap(),
            AdmissionStage::Approved
        );
        assert_eq!(provider.requests().await.unwrap(), attempts[2..]);
        // Rejection is scoped to the applicant as well as the request id.
        let other = AdmissionRequest {
            applicant: p2panda_core::SigningKey::generate().verifying_key(),
            request_id: attempts[0].request_id,
        };
        {
            let runtime = provider.runtime();
            let node = runtime.node.lock().await;
            node.store.record_admission_request(&other).await.unwrap();
        }
        provider.close().await.unwrap();
        let provider = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let expected: Vec<_> = attempts.into_iter().skip(2).chain([other]).collect();
        assert_eq!(
            provider.state_snapshot().await.unwrap().pending_admissions,
            expected
        );
        let named: Vec<_> = provider
            .requests_with_display_names()
            .await
            .unwrap()
            .into_iter()
            .map(|(request, _)| request)
            .collect();
        assert_eq!(named, expected);
        provider.close().await.unwrap();
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    #[tokio::test]
    #[ignore = "requires a disposable network namespace with IPv4 UDP blocked"]
    async fn idle_relay_session_selects_ipv6_before_the_first_product_ping() {
        use crate::{
            native_network::member_fusion_attempt_id,
            resources::{Resource, ResourceTable, ResourceUse},
        };
        use iroh::TransportAddr;
        use tokio::time::{sleep, timeout};

        let mut relay_config = iroh_relay::server::ServerConfig::default();
        relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
            Ipv4Addr::LOCALHOST,
            0,
        )));
        let relay = iroh_relay::server::Server::spawn(relay_config)
            .await
            .unwrap();
        let resources = ResourceConfig {
            udp_direct_disabled: true,
            tcp_direct_disabled: true,
            lan_discovery: crate::resources::LanDiscovery::Disabled,
            port_mapping: crate::resources::PortMapping::disabled(),
            maintenance: crate::maintenance_policy::MaintenancePolicy {
                exploration_interval_ms: 250,
                quality_interval_ms: 250,
                contact_timeout_ms: 8000,
                ..Default::default()
            },
            ..ResourceConfig::with_defaults(ResourceTable {
                revision: 1,
                resources: vec![Resource {
                    url: relay.http_url().unwrap().to_string(),
                    uses: [ResourceUse::DataRelay].into(),
                    limitation: "owned idle-session relay".into(),
                }],
            })
        };
        let root = tempfile::tempdir().unwrap();
        let provider = NativeClient::create_with_resources(
            root.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let invitation = provider
            .issue_precode(crate::service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let consumer = NativeClient::join_with_resources(
            root.path().join("consumer"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            resources,
        )
        .await
        .unwrap();
        assert_eq!(
            consumer.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        let peer_ids = [provider.address().id, consumer.address().id];
        consumer.close().await.unwrap();
        provider.close().await.unwrap();
        for name in ["provider", "consumer"] {
            let node = NativeNetwork::open(root.path().join(name)).await.unwrap();
            let mut resources = node.resource_configuration().unwrap();
            resources.udp_direct_disabled = false;
            node.save_resource_configuration(&resources).unwrap();
            node.close().await;
        }
        let (provider, consumer) = tokio::join!(
            NativeClient::open(root.path().join("provider"), Ipv4Addr::LOCALHOST),
            NativeClient::open(root.path().join("consumer"), Ipv4Addr::LOCALHOST),
        );
        let clients = [provider.unwrap(), consumer.unwrap()];
        let mut originals = Vec::new();
        for (side, client) in clients.iter().enumerate() {
            let connection = timeout(Duration::from_secs(12), async {
                loop {
                    if let Ok(connection) = client.test_member_connection(peer_ids[1 - side]).await
                    {
                        break connection;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("normal startup prepares the member without application traffic");
            assert!(connection.initial_data_path().is_relay());
            originals.push(connection);
        }
        let stable_ids: Vec<_> = originals
            .iter()
            .map(|connection| connection.stable_id())
            .collect();
        assert_eq!(
            member_fusion_attempt_id(&originals[0]).unwrap(),
            member_fusion_attempt_id(&originals[1]).unwrap()
        );
        let addresses: Vec<_> = clients
            .iter()
            .map(|client| {
                let bound = client
                    .runtime()
                    .resources
                    .endpoint()
                    .bound_sockets()
                    .into_iter()
                    .find(|address| address.is_ipv6())
                    .unwrap();
                std::net::SocketAddr::from((Ipv6Addr::LOCALHOST, bound.port()))
            })
            .collect();
        for (side, client) in clients.iter().enumerate() {
            client
                .runtime()
                .resources
                .member_fusion
                .as_ref()
                .unwrap()
                .0
                .learn_ip_candidates(
                    EndpointAddr::new(peer_ids[1 - side]).with_ip_addr(addresses[1 - side]),
                )
                .await;
        }
        timeout(Duration::from_secs(8), async {
            while !originals.iter().enumerate().all(|(side, connection)| {
                connection.paths().iter().any(|path| path.is_selected()
                    && path.remote_addr() == &TransportAddr::Ip(addresses[1 - side])
                    && path.stats().acknowledgment.is_some())
            }) {
                sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("the original idle relay session actively validates and selects IPv6 before its first business stream");
        eprintln!("IDLE_IPV6_BEFORE_BUSINESS stable_ids={stable_ids:?} bound={addresses:?}");
        let reply = clients[1]
            .ping(EndpointAddr::new(peer_ids[0]))
            .await
            .unwrap();
        assert_eq!(reply["reply"], "PONG");
        assert_eq!(reply["transport"]["connection"], stable_ids[1]);
        assert_eq!(
            clients[0]
                .test_member_connection(peer_ids[1])
                .await
                .unwrap()
                .stable_id(),
            stable_ids[0]
        );
        let [provider, consumer] = clients;
        consumer.close().await.unwrap();
        provider.close().await.unwrap();
        relay.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_client_pings_a_member_over_the_bound_ipv6_socket() {
        let dir = tempfile::tempdir().unwrap();
        let resources = ResourceConfig {
            replacement: Some(Vec::new()),
            tcp_direct_disabled: true,
            lan_discovery: crate::resources::LanDiscovery::Disabled,
            port_mapping: crate::resources::PortMapping::disabled(),
            // Ping must initiate the member session, not reuse a standby dial.
            maintenance: crate::maintenance_policy::MaintenancePolicy {
                standby_member_limit: Some(0),
                ..Default::default()
            },
            ..ResourceConfig::default()
        };
        let provider = NativeClient::create_with_resources(
            dir.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let mut invitation = provider
            .issue_precode(crate::service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let bound = provider
            .runtime()
            .resources
            .endpoint()
            .bound_sockets()
            .into_iter()
            .find(|socket| socket.is_ipv6())
            .expect("the native endpoint bound IPv6");
        let actual = std::net::SocketAddr::from((Ipv6Addr::LOCALHOST, bound.port()));
        let peer = provider.address().id;
        let target = EndpointAddr::new(peer).with_ip_addr(actual);
        // Reopening retains verified contacts. Do not seed an IPv4 alternative
        // during admission when testing the first data path over IPv6.
        invitation.address = target.clone();
        let path = dir.path().join("consumer");
        let consumer =
            NativeClient::join_with_resources(&path, &invitation, Ipv4Addr::LOCALHOST, resources)
                .await
                .unwrap();
        assert_eq!(
            consumer.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        consumer.close().await.unwrap();
        let consumer = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), consumer.ping(target.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply["reply"], "PONG");
        assert_eq!(reply["transport"]["peer"], peer.to_string());
        assert_eq!(
            reply["transport"]["initial_data_path"],
            json!({"Ip":actual})
        );
        println!("native-ipv6 {reply}");
        let desktop = |service| {
            let resources = consumer.runtime().resources.clone();
            let target = target.clone();
            async move { resources.connect_service(target, service).await.unwrap() }
        };
        let (input, stream) = tokio::join!(
            desktop(MemberService::DesktopInput),
            desktop(MemberService::DesktopStream)
        );
        let motion = input.datagrams(24).expect("mounted input writer");
        let pointer = stream.datagrams(18).expect("mounted pointer writer");
        drop((input, stream));
        consumer.close().await.unwrap();
        for sender in [motion, pointer] {
            assert_eq!(
                sender.send(b"late").unwrap_err().kind(),
                std::io::ErrorKind::BrokenPipe
            );
        }
        provider.close().await.unwrap();
    }

    fn mock_session(
        registry: &MemberSessionRegistry,
        peer: EndpointId,
        stable_id: usize,
    ) -> (DatagramLease, Attempts, tokio::sync::oneshot::Sender<()>) {
        let (started, attempts) = tokio::sync::mpsc::unbounded_channel();
        let (exit, wait) = tokio::sync::oneshot::channel();
        let lease = registry
            .try_spawn(
                peer,
                stable_id,
                || true,
                |cancel| {
                    let sink = MockSink {
                        started,
                        recalled: Default::default(),
                    };
                    let owner = MemberDatagramOwner {
                        stable_id,
                        scheduler: DatagramScheduler::spawn(sink, cancel),
                    };
                    (owner, async move { wait.await.unwrap() })
                },
            )
            .unwrap();
        (lease, attempts, exit)
    }

    fn no_new_session(
        registry: &MemberSessionRegistry,
        peer: EndpointId,
        stable_id: usize,
        current: bool,
    ) -> Option<DatagramLease> {
        registry.try_spawn::<std::future::Ready<()>>(
            peer,
            stable_id,
            || current,
            |_| panic!("unexpected session mount"),
        )
    }

    async fn wait_for_sessions(registry: &MemberSessionRegistry, remaining: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while registry.tasks.len() != remaining {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("exited session releases its mounted entry");
    }

    #[tokio::test]
    async fn member_session_registry_mounts_idempotently_and_reclaims_on_exit() {
        let cancel = CancellationToken::new();
        let registry = MemberSessionRegistry::new(cancel.clone());
        let peer = iroh::SecretKey::from_bytes(&[1; 32]).public();
        assert!(no_new_session(&registry, peer, 7, false).is_none());
        let (lease, mut attempts, exit) = mock_session(&registry, peer, 42);
        let duplicate = no_new_session(&registry, peer, 42, true).unwrap();
        let sender = duplicate.sender(2).unwrap();
        sender.send(b"DI").unwrap();
        let (bytes, done) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"DI"));
        done.send(()).unwrap();
        exit.send(()).unwrap();
        wait_for_sessions(&registry, 0).await;
        assert!(registry.mounted.lock().unwrap().is_empty());
        assert!(lease.sender(2).is_none());
        assert!(sender.send(b"DS").is_err());
        cancel.cancel();
        assert!(no_new_session(&registry, peer, 99, true).is_none());
        registry.close_and_wait().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_member_mounts_isolate_writers_and_revoke_only_the_replaced_generation() {
        let cancel = CancellationToken::new();
        let registry = MemberSessionRegistry::new(cancel.clone());
        let a = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let b = iroh::SecretKey::from_bytes(&[2; 32]).public();
        let mount = |peer, id| {
            let registry = registry.clone();
            tokio::spawn(async move { mock_session(&registry, peer, id) })
        };
        let (first, second) = tokio::join!(mount(a, 1), mount(b, 2));
        let (old, _old_attempts, exit_old) = first.unwrap();
        let (other, mut other_attempts, exit_other) = second.unwrap();
        let stale = old.sender(2).unwrap();
        let live = other.sender(2).unwrap();
        // Simulate VN retaining the scheduler after its session was replaced.
        let vn = registry.mounted.lock().unwrap()[&a].scheduler.clone();
        let (new, mut new_attempts, exit_new) = mock_session(&registry, a, 3);
        assert!(old.sender(2).is_none());
        assert_eq!(
            stale.send(b"DI").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert!(!vn.enqueue_normal(vec![frame(b"late")], 1u64));
        assert!(no_new_session(&registry, a, 1, false).is_none());
        exit_old.send(()).unwrap();
        wait_for_sessions(&registry, 2).await;
        let current = new.sender(2).unwrap();
        current.send(b"DI").unwrap();
        live.send(b"DS").unwrap();
        let (bytes, done) = next(&mut new_attempts).await;
        assert_eq!(bytes, frame(b"DI"));
        done.send(()).unwrap();
        let (bytes, done) = next(&mut other_attempts).await;
        assert_eq!(bytes, frame(b"DS"));
        done.send(()).unwrap();
        cancel.cancel();
        assert!(current.send(b"DI").is_err());
        assert!(live.send(b"DS").is_err());
        exit_new.send(()).unwrap();
        exit_other.send(()).unwrap();
        registry.close_and_wait().await;
    }

    #[test]
    fn member_sync_tracker_skips_steady_healthy_ticks_and_triggers_on_changes_or_new_session() {
        let peer = iroh::SecretKey::from_bytes(&[0x41; 32]).public();
        let eligible = std::collections::BTreeSet::from([peer]);
        let mut live_fused = BTreeMap::from([(peer, 101usize)]);
        let mut tracker = MemberSyncTracker::default();
        let t0 = tokio::time::Instant::now();
        let epoch0 = MemberSyncEpoch {
            gate_revision: 1,
            store_revision: 10,
        };

        tracker.observe_live_sessions(&live_fused, &eligible);
        // Initial session triggers an immediate sync.
        assert_eq!(
            tracker.next_action(&eligible, &live_fused, 1, epoch0, t0, |_| false, |_| true),
            Some(MemberSyncAction::SyncPeer {
                peer,
                active_session_id: Some(101),
            })
        );
        tracker.record_sync_success(peer, 1, epoch0, t0, Some(101));

        // 5s / 60s / 179s ticks with unchanged policy_rev & member_epoch skip repeat sync.
        for secs in [5u64, 60, 179] {
            assert_eq!(
                tracker.next_action(
                    &eligible,
                    &live_fused,
                    1,
                    epoch0,
                    t0 + Duration::from_secs(secs),
                    |_| false,
                    |_| true,
                ),
                None,
                "healthy steady peer must skip sync at +{secs}s"
            );
        }

        // At 180s steady anti-entropy fallback triggers one sync.
        assert_eq!(
            tracker.next_action(
                &eligible,
                &live_fused,
                1,
                epoch0,
                t0 + STEADY_HEALTHY_SYNC_INTERVAL,
                |_| false,
                |_| true,
            ),
            Some(MemberSyncAction::SyncPeer {
                peer,
                active_session_id: Some(101),
            })
        );
        let t1 = t0 + STEADY_HEALTHY_SYNC_INTERVAL;
        tracker.record_sync_success(peer, 1, epoch0, t1, Some(101));

        // Local policy revision bump triggers immediate sync.
        assert_eq!(
            tracker.next_action(
                &eligible,
                &live_fused,
                2,
                epoch0,
                t1 + Duration::from_secs(5),
                |_| false,
                |_| true,
            ),
            Some(MemberSyncAction::SyncPeer {
                peer,
                active_session_id: Some(101),
            })
        );
        tracker.record_sync_success(peer, 2, epoch0, t1 + Duration::from_secs(5), Some(101));

        // Local membership/store epoch bump triggers immediate sync.
        let epoch1 = MemberSyncEpoch {
            gate_revision: 2,
            store_revision: 11,
        };
        assert_eq!(
            tracker.next_action(
                &eligible,
                &live_fused,
                2,
                epoch1,
                t1 + Duration::from_secs(10),
                |_| false,
                |_| true,
            ),
            Some(MemberSyncAction::SyncPeer {
                peer,
                active_session_id: Some(101),
            })
        );
        tracker.record_sync_success(peer, 2, epoch1, t1 + Duration::from_secs(10), Some(101));

        // Re-established session (new stable_id) triggers immediate sync.
        live_fused.insert(peer, 202);
        tracker.observe_live_sessions(&live_fused, &eligible);
        assert_eq!(
            tracker.next_action(
                &eligible,
                &live_fused,
                2,
                epoch1,
                t1 + Duration::from_secs(12),
                |_| false,
                |_| true,
            ),
            Some(MemberSyncAction::SyncPeer {
                peer,
                active_session_id: Some(202),
            })
        );
    }

    #[test]
    fn member_sync_tracker_prioritizes_check_removal_over_policy_sync_and_never_starves_on_backoff()
    {
        use crate::{
            connection_coordinator::ConnectError,
            resources::ResourceContactError,
        };

        let peer = iroh::SecretKey::from_bytes(&[0x42; 32]).public();
        let eligible = std::collections::BTreeSet::from([peer]);
        let mut tracker = MemberSyncTracker::default();
        let now = tokio::time::Instant::now();
        let epoch = MemberSyncEpoch {
            gate_revision: 1,
            store_revision: 1,
        };

        // Pure timeout does NOT trigger check_removal; explicit rejection DOES.
        assert!(!is_policy_rejection_requiring_removal_check(
            &ResourceContactError::TemporarilyUnreachable {
                retry_after: Duration::from_secs(4),
                cause: Some("bounded contact attempt timed out".into()),
            }
        ));
        assert!(!is_policy_rejection_requiring_removal_check(
            &ResourceContactError::PathBudget(ConnectError::DeadlineExceeded)
        ));
        assert!(is_policy_rejection_requiring_removal_check(
            &ResourceContactError::PathBudget(ConnectError::IdentityOrAdmissionRejected)
        ));
        assert!(is_policy_rejection_requiring_removal_check(
            &ResourceContactError::TemporarilyUnreachable {
                retry_after: Duration::from_secs(1),
                cause: Some("identity or admission rejected".into()),
            }
        ));

        // Active FUSED_MEMBER_ALPN session disconnecting abnormally inserts peer into check_removal.
        let live = BTreeMap::from([(peer, 77usize)]);
        tracker.observe_live_sessions(&live, &eligible);
        let empty = BTreeMap::new();
        tracker.observe_live_sessions(&empty, &eligible);
        assert!(tracker.check_removal.contains(&peer));

        // Even while Background/Standby is in 300s offline backoff, check_removal runs FIRST via Recovery.
        assert_eq!(
            tracker.next_action(
                &eligible,
                &empty,
                1,
                epoch,
                now,
                |_| true, // Background/Standby backed off!
                |_| true, // Recovery ready!
            ),
            Some(MemberSyncAction::CheckRemoval(peer))
        );

        // If Recovery is deferred/backed off and no wire request completed, peer MUST stay in check_removal.
        tracker.finish_removal_check(peer, RemovalCheckOutcome::Deferred);
        assert!(tracker.check_removal.contains(&peer));
        assert_eq!(
            tracker.next_action(&eligible, &empty, 1, epoch, now, |_| true, |_| false),
            None
        );
        assert!(
            tracker.check_removal.contains(&peer),
            "skipped check_removal due to backoff must never drop peer"
        );

        // Once Recovery is ready and completes on the wire, peer is removed from check_removal.
        assert_eq!(
            tracker.next_action(&eligible, &empty, 1, epoch, now, |_| true, |_| true),
            Some(MemberSyncAction::CheckRemoval(peer))
        );
        tracker.finish_removal_check(peer, RemovalCheckOutcome::Completed);
        assert!(!tracker.check_removal.contains(&peer));

        // Offline peer without active session shares offline backoff and is skipped for SyncPeer.
        assert_eq!(
            tracker.next_action(&eligible, &empty, 1, epoch, now, |_| true, |_| true),
            None
        );
    }

    #[test]
    fn service_sync_notify_wakes_live_peers_without_redundant_policy_sync_or_offline_storm() {
        let online = iroh::SecretKey::from_bytes(&[0x43; 32]).public();
        let offline = iroh::SecretKey::from_bytes(&[0x44; 32]).public();
        let eligible = std::collections::BTreeSet::from([online, offline]);
        let live_fused = BTreeMap::from([(online, 303usize)]);
        let mut tracker = MemberSyncTracker::default();
        let t0 = tokio::time::Instant::now();
        let epoch = MemberSyncEpoch {
            gate_revision: 1,
            store_revision: 1,
        };

        tracker.observe_live_sessions(&live_fused, &eligible);
        tracker.record_sync_success(online, 1, epoch, t0, Some(303));
        assert!(!tracker.needs_network_policy_sync(
            online,
            1,
            t0 + Duration::from_secs(5),
            Some(303),
        ));

        // Local service change wakes online peer without requiring a redundant
        // network policy sync, while backed-off offline peer stays asleep.
        tracker.observe_service_sync(1, &eligible);
        assert_eq!(
            tracker.next_action(
                &eligible,
                &live_fused,
                1,
                epoch,
                t0 + Duration::from_secs(5),
                |p| p == offline,
                |_| true,
            ),
            Some(MemberSyncAction::SyncPeer {
                peer: online,
                active_session_id: Some(303),
            })
        );
        assert!(!tracker.needs_network_policy_sync(
            online,
            1,
            t0 + Duration::from_secs(5),
            Some(303),
        ));
        tracker.record_sync_success(online, 1, epoch, t0 + Duration::from_secs(5), Some(303));

        assert_eq!(
            tracker.next_action(
                &eligible,
                &live_fused,
                1,
                epoch,
                t0 + Duration::from_secs(6),
                |p| p == offline,
                |_| true,
            ),
            None,
            "backed-off offline peer must not be woken by local service change"
        );
    }

    #[test]
    fn physical_uplink_filter_ignores_virtual_tun_churn_and_wakes_on_real_uplink_change() {
        use std::net::SocketAddr;

        let peer = iroh::SecretKey::from_bytes(&[0x45; 32]).public();
        let base_addr = iroh::EndpointAddr::new(peer).with_addrs([
            iroh::TransportAddr::Ip("192.168.1.50:41641".parse::<SocketAddr>().unwrap()),
            iroh::TransportAddr::Ip("100.64.0.1:41641".parse::<SocketAddr>().unwrap()),
            iroh::TransportAddr::Ip("[fd12:3456:789a::1]:41641".parse::<SocketAddr>().unwrap()),
            iroh::TransportAddr::Ip("127.0.0.1:41641".parse::<SocketAddr>().unwrap()),
            iroh::TransportAddr::Ip("[fe80::1]:41641".parse::<SocketAddr>().unwrap()),
        ]);
        let fp1 = physical_uplink_fingerprint(&base_addr);
        assert_eq!(
            fp1,
            std::collections::BTreeSet::from(["192.168.1.50".parse().unwrap()])
        );

        // Self-induced MioCube Wintun / ULA churn does NOT change the physical fingerprint.
        let tun_churn = iroh::EndpointAddr::new(peer).with_addrs([
            iroh::TransportAddr::Ip("192.168.1.50:41641".parse::<SocketAddr>().unwrap()),
            iroh::TransportAddr::Ip("100.64.0.9:41641".parse::<SocketAddr>().unwrap()),
            iroh::TransportAddr::Ip("[fd99:1111:2222::5]:41641".parse::<SocketAddr>().unwrap()),
        ]);
        let fp2 = physical_uplink_fingerprint(&tun_churn);
        assert!(!physical_uplink_changed(&fp1, &fp2));

        // Dropping offline (empty physical set) does not wake backoff prematurely.
        let empty = std::collections::BTreeSet::new();
        assert!(!physical_uplink_changed(&fp2, &empty));

        // Switching to a new physical uplink DOES trigger a backoff wake.
        let roamed = iroh::EndpointAddr::new(peer).with_addrs([iroh::TransportAddr::Ip(
            "10.0.0.42:41641".parse::<SocketAddr>().unwrap(),
        )]);
        let fp3 = physical_uplink_fingerprint(&roamed);
        assert!(physical_uplink_changed(&fp2, &fp3));
        assert!(physical_uplink_changed(&empty, &fp3));
    }
}

#[cfg(all(test, feature = "nat-lab-test-hooks"))]
#[path = "native_client_dual_stack_tests.rs"]
mod dual_stack_tests;

#[cfg(all(test, target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "native_client_relay_performance_tests.rs"]
mod relay_performance_tests;

#[cfg(feature = "member-signaling-test-hooks")]
impl NativeClient {
    #[doc(hidden)]
    pub fn test_member_relay_counts(&self) -> Option<(u64, u64, u64)> {
        self.runtime()
            .resources
            .member_relay
            .as_ref()
            .map(|relay| relay.test_counts())
    }
}

#[cfg(target_os = "android")]
#[derive(Clone, Debug)]
pub struct AndroidLinkSnapshot {
    pub name: String,
    pub index: Option<u32>,
    pub is_default: bool,
    pub overlay: bool,
    pub addresses: Vec<(std::net::IpAddr, u8)>,
}

#[cfg(target_os = "android")]
impl NativeClient {
    pub fn publish_android_interfaces(snapshot: Option<Vec<AndroidLinkSnapshot>>) {
        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, Ipv6Net, State,
        };
        use std::net::IpAddr;
        State::publish_android_interfaces(snapshot.map(|mut links| {
            links.sort_by(|a, b| a.name.cmp(&b.name));
            links
                .into_iter()
                .map(|mut link| {
                    let index = link.index.unwrap_or(0);
                    link.addresses.sort_unstable();
                    link.addresses.dedup();
                    let addrs = link
                        .addresses
                        .into_iter()
                        .filter_map(|(ip, bits)| match ip {
                            IpAddr::V4(ip) => Ipv4Net::new(ip, bits).ok().map(IpNet::V4),
                            IpAddr::V6(ip) => Ipv6Net::new(ip, bits).ok().map(|net| IpNet::V6 {
                                net,
                                scope_id: if ip.is_unicast_link_local() { index } else { 0 },
                                flags: Default::default(),
                            }),
                        })
                        .collect();
                    Interface::from_spec(InterfaceSpec {
                        name: link.name,
                        index,
                        is_up: true,
                        is_default_route: link.is_default,
                        kind: if link.overlay {
                            InterfaceKind::Tunnel
                        } else {
                            InterfaceKind::Regular
                        },
                        addrs,
                        friendly_name: None,
                        description: None,
                        mac_addr: None,
                    })
                })
                .collect()
        }));
    }

    /// The Endpoint fans out to its custom transports (including TCP), as well
    /// as refreshing its netwatch monitor and UDP/relay address observations.
    pub async fn android_network_changed(&self) {
        self.runtime().resources.endpoint().network_change().await;
    }

    /// # Safety
    /// Both pointers must remain valid until process exit, and installation
    /// must occur once, before the first endpoint reads system DNS settings.
    pub unsafe fn install_android_jni_context(
        vm: *mut std::ffi::c_void,
        application: *mut std::ffi::c_void,
    ) {
        unsafe { iroh::dns::install_android_jni_context(vm, application) }
    }
}

#[cfg(any(target_os = "android", feature = "miocube-test-hooks"))]
impl NativeClient {
    pub fn android_virtual_network_runtime(
        &self,
    ) -> miocube_types::virtual_network::VirtualNetworkRuntimeDto {
        self.runtime().virtual_network.android_runtime_status()
    }
}

#[cfg(target_os = "android")]
pub mod android_clipboard {
    use serde::{Deserialize, Serialize};
    use std::sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    };
    use tokio::sync::watch;

    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    pub enum ClipboardSnapshot {
        RelayableText {
            item_id: String,
            text: String,
        },
        ChangedNonRelayable {
            item_id: String,
            reason: ClipboardNonRelayableReason,
        },
        MioCubeOwned {
            item_id: String,
        },
        Empty,
        Unreadable {
            reason: String,
        },
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ClipboardNonRelayableReason {
        Sensitive,
        LocalSecret,
        NonPlainText,
    }

    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    pub enum ClipboardWriteResult {
        Written { item_id: String },
        SkippedLocalChanged { current: ClipboardSnapshot },
        DeferredUnfocused,
        Failed { reason: String },
    }

    pub struct ClipboardBridge {
        pub session: fn(u64, bool),
        pub read: fn(u64) -> ClipboardSnapshot,
        pub write: fn(u64, &str, Option<&str>) -> ClipboardWriteResult,
    }

    static BRIDGE: OnceLock<ClipboardBridge> = OnceLock::new();
    struct Session {
        latest: u64,
        active: bool,
    }

    static SESSION: Mutex<Session> = Mutex::new(Session {
        latest: 0,
        active: false,
    });
    static CHANGES: LazyLock<watch::Sender<Option<u64>>> = LazyLock::new(|| watch::channel(None).0);

    pub fn allocate_clipboard_session_generation() -> Option<u64> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n <= i64::MAX as u64).then(|| n + 1)
        })
        .ok()
    }

    pub fn register_bridge(bridge: ClipboardBridge) {
        let _ = BRIDGE.set(bridge);
    }

    pub fn notify_clipboard_session_started(generation: u64) {
        if generation == 0 || generation > i64::MAX as u64 {
            return;
        }
        {
            let mut session = SESSION.lock().unwrap();
            if generation <= session.latest {
                return;
            }
            *session = Session {
                latest: generation,
                active: true,
            };
            CHANGES.send_replace(Some(generation));
        }
        if let Some(bridge) = BRIDGE.get() {
            (bridge.session)(generation, true);
        }
    }

    pub fn notify_clipboard_session_stopped(generation: u64) {
        {
            let mut session = SESSION.lock().unwrap();
            if !session.active || session.latest != generation {
                return;
            }
            session.active = false;
            CHANGES.send_replace(None);
        }
        if let Some(bridge) = BRIDGE.get() {
            (bridge.session)(generation, false);
        }
    }

    pub fn is_current(generation: u64) -> bool {
        let session = SESSION.lock().unwrap();
        session.active && session.latest == generation
    }

    pub fn notify_changed(generation: u64) {
        let session = SESSION.lock().unwrap();
        if session.active && session.latest == generation {
            CHANGES.send_replace(Some(generation));
        }
    }

    pub fn subscribe_changes() -> watch::Receiver<Option<u64>> {
        CHANGES.subscribe()
    }

    pub fn read_clipboard_snapshot(generation: u64) -> ClipboardSnapshot {
        match BRIDGE.get().filter(|_| is_current(generation)) {
            Some(bridge) => (bridge.read)(generation),
            None => ClipboardSnapshot::Unreadable {
                reason: "inactive clipboard session".into(),
            },
        }
    }

    pub fn write_remote_clipboard(
        generation: u64,
        text: &str,
        expected_item_id: Option<&str>,
    ) -> ClipboardWriteResult {
        match BRIDGE.get().filter(|_| is_current(generation)) {
            Some(bridge) => (bridge.write)(generation, text, expected_item_id),
            None => ClipboardWriteResult::Failed {
                reason: "inactive clipboard session".into(),
            },
        }
    }

    pub(crate) fn stop_active_session() {
        let generation = SESSION.lock().unwrap().latest;
        notify_clipboard_session_stopped(generation);
    }
}

#[cfg(target_os = "android")]
impl NativeClient {
    pub fn android_stop_clipboard_session(&self) {
        android_clipboard::stop_active_session();
    }
}

impl NativeClient {
    pub async fn network_policy_snapshot(
        &self,
    ) -> Result<miocube_types::network_policy::NetworkPolicySnapshotDto, ClientError> {
        use n0_watcher::Watcher as _;
        let runtime = self.runtime();
        let holds_genesis = runtime.node.lock().await.saved_genesis_credential().is_ok();
        let relay_auth_error = runtime
            .resources
            .endpoint()
            .relay_statuses()
            .get()
            .into_iter()
            .find_map(|(url, status)| {
                status
                    .auth_denied_reason()
                    .map(|reason| format!("中继 {url} 鉴权被拒绝：{reason}"))
            });
        Ok(runtime
            .network_policy
            .snapshot_dto(holds_genesis, relay_auth_error)
            .await)
    }

    pub async fn save_network_policy(
        &self,
        policy: miocube_types::network_policy::NetworkAccessPolicy,
    ) -> Result<miocube_types::network_policy::NetworkPolicySnapshotDto, ClientError> {
        let runtime = self.runtime();
        let (dto, signed) = {
            let node = runtime.node.lock().await;
            runtime
                .network_policy
                .seal_and_apply_genesis_policy(&node, &runtime.resources, policy)
                .await?
        };
        // Immediately fan out the newly sealed SignedNetworkPolicy using the
        // runtime's tracked task set & cancel token so shutdown cleanly aborts
        // any in-flight broadcasts.
        let gate = runtime.node.lock().await.admission_gate().clone();
        if let Some((_, peers)) = gate.member_contact_snapshot(None) {
            for peer in peers {
                let node = runtime.node.clone();
                let resources = runtime.resources.clone();
                let net_policy = runtime.network_policy.clone();
                let offered = signed.clone();
                let cancel = runtime.cancel.clone();
                runtime.removal_commits.spawn(async move {
                    tokio::select! {
                        _ = cancel.cancelled() => {},
                        _ = crate::native_network_policy::sync_policy_with_peer(
                            peer,
                            &node,
                            &resources,
                            &net_policy,
                            Some(offered),
                            crate::resources::ContactClass::Foreground,
                        ) => {},
                    }
                });
            }
        }
        Ok(dto)
    }

    pub async fn reset_network_policy_official(
        &self,
    ) -> Result<miocube_types::network_policy::NetworkPolicySnapshotDto, ClientError> {
        self.save_network_policy(
            miocube_types::network_policy::NetworkAccessPolicy::default_official(),
        )
        .await
    }

    pub fn local_network_prefs(&self) -> miocube_types::network_policy::LocalNetworkPrefs {
        self.runtime().network_policy.local_network_prefs()
    }

    pub async fn save_local_network_prefs(
        &self,
        prefs: miocube_types::network_policy::LocalNetworkPrefs,
    ) -> Result<miocube_types::network_policy::LocalNetworkPrefs, ClientError> {
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let saved = runtime
            .network_policy
            .save_and_apply_local_prefs(&node, &runtime.resources, prefs)
            .await?;
        runtime
            .resources
            .endpoint()
            .set_physical_egress_preferred(saved.egress_mode.prefers_physical_uplink());
        Ok(saved)
    }

    pub async fn probe_custom_node(
        &self,
        url: &str,
        auth_token: Option<&str>,
    ) -> Result<miocube_types::network_policy::CustomNodeProbeResult, ClientError> {
        let saved_token = if auth_token.is_none_or(|t| t.trim().is_empty()) {
            let runtime = self.runtime();
            let (current_policy, _) = runtime.network_policy.current_policy_and_signed().await;
            current_policy.relay_auth_token(url).cloned()
        } else {
            None
        };
        let effective_token = auth_token
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .or_else(|| saved_token.as_ref().map(|s| s.as_str()));
        crate::node_probe::probe_custom_node(
            url,
            effective_token,
            std::time::Duration::from_secs(5),
        )
        .await
            .map_err(|err| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()).into()
            })
    }

    pub fn notification_sound_enabled(&self) -> bool {
        self.runtime().notifications.sound_enabled()
    }

    pub fn set_notification_sound_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.notifications.set_sound_enabled(enabled);
        let dir = runtime
            .node
            .try_lock()
            .map(|n| n.directory.clone())
            .ok();
        if let Some(dir) = dir {
            runtime
                .network_policy
                .update_persisted_daily_subprefs(&dir, |p| {
                    p.notification_sound_enabled = enabled;
                })?;
        }
        Ok(())
    }

    pub async fn daily_service_subprefs(&self) -> miocube_types::network_policy::DailyServiceSubprefsDto {
        let runtime = self.runtime();
        let autostart_enabled =
            crate::windows_service::config::install_plan::query_desktop_autostart_enabled().ok();
        miocube_types::network_policy::DailyServiceSubprefsDto {
            clipboard_allow_images: runtime.clipboard.allow_images(),
            notification_sound_enabled: runtime.notifications.sound_enabled(),
            desktop_input_sync_lock_screen: runtime.desktop_input.sync_lock_screen(),
            autostart_enabled,
        }
    }

    pub async fn set_daily_service_subprefs(
        &self,
        subprefs: miocube_types::network_policy::DailyServiceSubprefsDto,
    ) -> Result<miocube_types::network_policy::DailyServiceSubprefsDto, ClientError> {
        let runtime = self.runtime();
        runtime
            .clipboard
            .set_allow_images(subprefs.clipboard_allow_images);
        runtime
            .notifications
            .set_sound_enabled(subprefs.notification_sound_enabled);
        runtime
            .desktop_input
            .set_sync_lock_screen(subprefs.desktop_input_sync_lock_screen);
        let dir = runtime.node.lock().await.directory.clone();
        runtime
            .network_policy
            .update_persisted_daily_subprefs(&dir, |p| {
                p.clipboard_allow_images = subprefs.clipboard_allow_images;
                p.notification_sound_enabled = subprefs.notification_sound_enabled;
                p.desktop_input_sync_lock_screen = subprefs.desktop_input_sync_lock_screen;
            })?;
        if let Some(auto_enabled) = subprefs.autostart_enabled {
            let _ = crate::windows_service::config::install_plan::set_desktop_autostart_enabled(
                auto_enabled,
                None,
            );
        }
        Ok(self.daily_service_subprefs().await)
    }
}

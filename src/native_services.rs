//! Durable Native adapter for the shared service ledger and public operations.
use crate::{
    control_protocol::AuthenticatedControl,
    forwarding::Protocol,
    native_client::ClientError,
    native_file_transfer::NativeFiles,
    native_forwarding::ServeConfig,
    native_network::NativeNetwork,
    service_policy::{
        GuestInvitation, GuestStatus, Service, ServiceAccess, ServiceAction, ServiceRule,
    },
    service_protocol::{MemberSync, MemberSyncMembership, MemberSyncMode, ServiceBundle},
};
use p2panda_core::{Hash, VerifyingKey};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, Notify};

pub(crate) struct NativeServices {
    path: PathBuf,
    records: Vec<Vec<u8>>,
    policy_writer: Arc<Mutex<()>>,
    service_sync_notify: Option<Arc<Notify>>,
    access_projection: std::sync::Mutex<Option<AccessProjection>>,
    published_access: Option<PublishedAccess>,
    pub guest: Option<GuestInvitation>,
    clipboard: Option<std::sync::Weak<crate::native_clipboard::NativeClipboard>>,
    initial_serve: Option<ServeConfig>,
    forwarding: Option<std::sync::Weak<crate::native_forwarding::NativeForwarding>>,
    web: Option<std::sync::Weak<crate::native_web::NativeWeb>>,
    terminal: Option<std::sync::Weak<crate::native_terminal::NativeTerminal>>,
    desktop_input: Option<std::sync::Weak<crate::native_desktop_input::NativeDesktopInput>>,
    desktop_stream: Option<std::sync::Weak<crate::desktop_stream::Provider>>,
}

struct PublishedAccess {
    management_records: usize,
    valid_at: std::ops::Range<u64>,
}

struct AccessProjection {
    anchor: crate::management_auth::NetworkAnchor,
    local: VerifyingKey,
    management_records: i64,
    access: Arc<ServiceAccess>,
}

impl NativeServices {
    /// Reserve the ledger writer before taking either runtime mutex. Policy
    /// readers do not wait on disk, and no writer can replace a staged ledger.
    pub(crate) async fn lock_policy_writer(services: &Mutex<Self>) -> tokio::sync::OwnedMutexGuard<()> {
        let writer = services.lock().await.policy_writer.clone();
        writer.lock_owned().await
    }

    pub(crate) fn set_service_sync_notify(&mut self, notify: Arc<Notify>) {
        self.service_sync_notify = Some(notify);
    }

    fn notify_service_sync(&self) {
        if let Some(notify) = &self.service_sync_notify {
            notify.notify_one();
        }
    }

    pub(crate) fn attach_runtimes(
        &mut self,
        files: &Arc<NativeFiles>,
        clipboard: &Arc<crate::native_clipboard::NativeClipboard>,
        forwarding: &Arc<crate::native_forwarding::NativeForwarding>,
        web: &Arc<crate::native_web::NativeWeb>,
        terminal: &Arc<crate::native_terminal::NativeTerminal>,
        desktop_input: &Arc<crate::native_desktop_input::NativeDesktopInput>,
        desktop_stream: &Arc<crate::desktop_stream::Provider>,
        access: ServiceAccess,
    ) {
        // NativeClient attaches the runtimes before binding the endpoint.
        if let Some(config) = self.initial_serve.take() {
            forwarding.restore_serve_config(config);
        }
        self.clipboard = Some(Arc::downgrade(clipboard));
        self.forwarding = Some(Arc::downgrade(forwarding));
        self.web = Some(Arc::downgrade(web));
        self.terminal = Some(Arc::downgrade(terminal));
        self.desktop_input = Some(Arc::downgrade(desktop_input));
        self.desktop_stream = Some(Arc::downgrade(desktop_stream));
        self.publish_access(files, access);
    }

    pub(crate) async fn refresh_access(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
    ) -> Result<(), ClientError> {
        self.publish_access(files, self.access(node).await?);
        Ok(())
    }

    pub(crate) fn access_refresh_due(&self, node: &NativeNetwork) -> bool {
        let now = crate::service_policy::now();
        self.published_access.as_ref().is_none_or(|published| {
            published.management_records != node.store.authorization().headers().len()
                || !published.valid_at.contains(&now)
        })
    }

    fn publish_access(&mut self, files: &Arc<NativeFiles>, access: ServiceAccess) {
        // Each service ledger write publishes here. Between writes only a new
        // committed management record or the wall clock can change access.
        let now = crate::service_policy::now();
        let next_expiry = access
            .ledger
            .guests()
            .into_iter()
            .filter(|grant| !grant.ended && grant.guest.is_some() && grant.expires > now)
            .map(|grant| grant.expires)
            .min()
            .unwrap_or(u64::MAX);
        let published = PublishedAccess {
            management_records: access.auth.headers().len(),
            valid_at: now..next_expiry,
        };
        if let Some(terminal) = self.terminal.as_ref().and_then(std::sync::Weak::upgrade) {
            terminal.enforce_access(&access);
        }
        if let Some(web) = self.web.as_ref().and_then(std::sync::Weak::upgrade) {
            web.enforce_access(&access);
        }
        if let Some(forwarding) = self.forwarding.as_ref().and_then(std::sync::Weak::upgrade) {
            forwarding.enforce_access(&access);
        }
        if let Some(clipboard) = self.clipboard.as_ref().and_then(std::sync::Weak::upgrade) {
            clipboard.enforce_access(&access);
        }
        if let Some(input) = self.desktop_input.as_ref().and_then(std::sync::Weak::upgrade) {
            input.enforce_access(&access);
        }
        if let Some(stream) = self.desktop_stream.as_ref().and_then(std::sync::Weak::upgrade) {
            stream.enforce_access(&access);
        }
        files.update_access(access);
        self.published_access = Some(published);
    }
    pub async fn declare_clipboard(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        capable: bool,
        enabled: bool,
    ) -> Result<(), ClientError> {
        let access = self.access_shared(node)?;
        if !access.member(access.local) || self.guest.is_some() {
            return Ok(());
        }
        if let Some(change) = access.declaration_change(Service::Clipboard, capable, enabled) {
            self.apply(node, files, change).await?;
        }
        Ok(())
    }
    pub async fn declare_files(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        enabled: bool,
    ) -> Result<(), ClientError> {
        let access = self.access_shared(node)?;
        if !access.member(access.local) || self.guest.is_some() {
            return Ok(());
        }
        if let Some(change) = access.declaration_change(Service::Files, true, enabled) {
            self.apply(node, files, change).await?;
        }
        Ok(())
    }

    pub(crate) async fn declare_desktop_input(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        (capable, enabled): (bool, bool),
    ) -> Result<(), ClientError> {
        let access = self.access_shared(node)?;
        if self.guest.is_none()
            && (capable || access.ledger.declaration(access.local, Service::DesktopInput).is_some())
            && let Some(change) = access.declaration_change(Service::DesktopInput, capable, enabled)
        {
            self.apply(node, files, change).await?;
        }
        Ok(())
    }
    pub async fn load(node: &NativeNetwork) -> Result<Self, ClientError> {
        let path = node.directory.join("services.records");
        let records = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let guest = match std::fs::read(node.directory.join("services.guest-invitation")) {
            Ok(bytes) => Some(GuestInvitation::decode(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if guest.as_ref().is_some_and(|g| g.anchor != node.anchor) {
            return Err("guest belongs to another network".into());
        }
        let state = Self {
            path,
            records,
            policy_writer: Arc::default(),
            service_sync_notify: None,
            access_projection: Default::default(),
            published_access: None,
            guest,
            clipboard: None,
            initial_serve: Some(ServeConfig::load(&node.directory)?),
            forwarding: None,
            web: None,
            terminal: None,
            desktop_input: None,
            desktop_stream: None,
        };
        state.access_shared(node)?;
        Ok(state)
    }
    pub async fn snapshot(&self, node: &NativeNetwork) -> Result<ServiceBundle, ClientError> {
        let management = node
            .store
            .applied_records()
            .await?
            .iter()
            .map(|r| (r.header().to_vec(), r.body().map(Vec::from)))
            .collect();
        Ok(ServiceBundle {
            management,
            services: self.records.clone(),
        })
    }

    async fn member_sync(
        &self,
        node: &NativeNetwork,
        mode: MemberSyncMode,
    ) -> Result<MemberSync, ClientError> {
        Ok(MemberSync::new(
            self.snapshot(node).await?,
            node.device_naming.names.for_members(&node.store.nodes()),
            mode,
        ))
    }

    pub(crate) async fn declare_forwarding(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
    ) -> Result<(), ClientError> {
        let forwarding = self.forwarding.as_ref().and_then(std::sync::Weak::upgrade);
        let Some(forwarding) = forwarding else {
            return Ok(());
        };
        let access = self.access_shared(node)?;
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            let service = protocol.service();
            let enabled = forwarding.provider_enabled(protocol);
            if let Some(change) = access
                .declaration_change(service, true, enabled)
                .or_else(|| access.refresh_declaration(service, true, enabled))
            {
                self.apply(node, files, change).await?;
            }
        }
        Ok(())
    }

    async fn refresh_local_declarations(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
    ) -> Result<(), ClientError> {
        use std::sync::Weak;

        // Also repairs the declaration if a shutdown interrupted publication
        // after the private configuration was committed.
        self.declare_forwarding(node, files).await?;
        let clipboard = self.clipboard.as_ref().and_then(Weak::upgrade);
        let clipboard_enabled = clipboard
            .as_ref()
            .is_some_and(|clipboard| clipboard.status().enabled);
        let probed_read = clipboard
            .as_ref()
            .and_then(|clipboard| clipboard.probed_capability())
            .map(|capability| capability.read);
        if let Some(capable) = probed_read {
            // A companion can come and go without changing membership or the
            // saved enable setting. Publish its live availability in full sync.
            self.declare_clipboard(node, files, capable, capable && clipboard_enabled)
                .await?;
        }
        let access = self.access_shared(node)?;
        if !access.has_stale_local_declarations() {
            return Ok(());
        }
        let (clipboard_capable, clipboard_enabled) = match probed_read {
            Some(capable) => (capable, capable && clipboard_enabled),
            None => (
                clipboard_enabled || crate::system_clipboard::current_capability().await.read,
                clipboard_enabled,
            ),
        };
        let web_enabled = self
            .web
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|web| web.provider_enabled());
        let (terminal_capable, terminal_enabled) = self
            .terminal
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or((false, false), |terminal| terminal.provider_capability());
        let (input_capable, input_enabled) = self
            .desktop_input
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or((false, false), |input| input.capability());
        let declarations = [
            (Service::Files, true, files.enabled()),
            (Service::Clipboard, clipboard_capable, clipboard_enabled),
            (Service::Web, web_enabled, web_enabled),
            (Service::Terminal, terminal_capable, terminal_enabled),
            (Service::DesktopInput, input_capable, input_enabled),
        ];
        for (service, capable, enabled) in declarations {
            if let Some(change) = access.refresh_declaration(service, capable, enabled) {
                self.apply(node, files, change).await?;
            }
        }
        let enabled = self
            .desktop_stream
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|stream| stream.persisted_enabled());
        if let Some(change) = access.refresh_declaration(Service::DesktopStream, enabled, enabled) {
            self.apply(node, files, change).await?;
        }
        Ok(())
    }

    async fn merge_member_sync(
        &mut self,
        node: &mut NativeNetwork,
        files: &Arc<NativeFiles>,
        sync: MemberSync,
    ) -> Result<(), ClientError> {
        let mode = sync.mode();
        self.merge(node, files, sync.bundle).await?;
        if mode == MemberSyncMode::Management {
            return Ok(());
        }
        let members = node.store.nodes();
        node.update_device_names(|names| {
            names.merge_members(&members, sync.device_names);
            Ok(())
        })?;
        Ok(())
    }
    pub async fn access(&self, node: &NativeNetwork) -> Result<ServiceAccess, ClientError> {
        Ok(self.access_shared(node)?.as_ref().clone())
    }

    /// Read the committed authorization graph without loading or replaying its
    /// originals. Time-dependent guest checks still use the current clock.
    pub(crate) fn access_shared(
        &self,
        node: &NativeNetwork,
    ) -> Result<Arc<ServiceAccess>, ClientError> {
        let (auth, management_records) = node.store.authorization_snapshot();
        let local = node.node_key.verifying_key();
        let mut projection = self.access_projection.lock().unwrap();
        if let Some(saved) = projection.as_ref()
            && saved.anchor == node.anchor
            && saved.local == local
            && saved.management_records == management_records
        {
            return Ok(saved.access.clone());
        }
        if self.records.len() > crate::service_policy::MAX_RECORDS {
            return Err(crate::service_policy::PolicyError::History.into());
        }
        let ledger =
            crate::service_policy::ServiceLedger::replay(node.anchor, &auth, &self.records)?;
        let access = Arc::new(ServiceAccess {
            local,
            auth: auth.clone(),
            ledger,
        });
        *projection = Some(AccessProjection {
            anchor: node.anchor,
            local,
            management_records,
            access: access.clone(),
        });
        Ok(access)
    }
    pub async fn apply(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        mut command: ServiceAction,
    ) -> Result<Hash, ClientError> {
        let access = self.access_shared(node)?;
        if let ServiceAction::Declare {
            provider,
            service,
            capable,
            enabled,
            ..
        } = &mut command
            && *provider == access.local
        {
            let protocol = match service {
                Service::TcpForward => Some(Protocol::Tcp),
                Service::UdpForward => Some(Protocol::Udp),
                _ => None,
            };
            let before = (*capable, *enabled);
            if let (Some(config), Some(protocol)) = (&self.initial_serve, protocol) {
                // Before attach_runtimes, NativeClient's startup declarations
                // use an off default. The loaded provider config owns that state.
                *enabled = config.provider_enabled(protocol);
            } else if *service == Service::Web && !*enabled {
                // Disabling Web currently discards its provider config.
                *capable = false;
            }
            if before != (*capable, *enabled)
                && let Some(previous) = access.ledger.declaration(*provider, *service)
                && (previous.capable, previous.enabled) == (*capable, *enabled)
                && access.declaration_is_current(&previous)
            {
                return Ok(previous.revision);
            }
        }
        let bytes = access
            .ledger
            .author(node.anchor, &access.auth, &node.node_key, command)?;
        let id = Hash::digest(&bytes);
        self.accept(node, files, bytes).await?;
        // Desktop declarations and policy updates also come through this
        // writer. Merging a peer's records does not schedule another exchange.
        self.notify_service_sync();
        Ok(id)
    }

    pub(crate) fn prepare_policy_update(
        &self,
        node: &NativeNetwork,
        access: &ServiceAccess,
        actions: Vec<ServiceAction>,
    ) -> Result<Option<(PathBuf, Vec<Vec<u8>>)>, ClientError> {
        if actions.is_empty() {
            return Ok(None);
        }
        let mut ledger = access.ledger.clone();
        for action in actions {
            let record = ledger.author(node.anchor, &access.auth, &node.node_key, action)?;
            ledger = ledger.merge(node.anchor, &access.auth, &[record])?;
        }
        Ok(Some((self.path.clone(), ledger.records().to_vec())))
    }

    pub(crate) fn publish_saved_policy(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        records: Vec<Vec<u8>>,
    ) -> Result<Arc<ServiceAccess>, ClientError> {
        self.records = records;
        *self.access_projection.get_mut().unwrap() = None;
        // Management may have changed while the writer was on disk. Publish
        // against the currently committed authority, not the signing snapshot.
        let access = self.access_shared(node)?;
        self.publish_access(files, access.as_ref().clone());
        self.notify_service_sync();
        Ok(access)
    }
    pub async fn accept(
        &mut self,
        node: &NativeNetwork,
        files: &Arc<NativeFiles>,
        bytes: Vec<u8>,
    ) -> Result<(), ClientError> {
        let access = self.access(node).await?;
        let ledger = access.ledger.merge(node.anchor, &access.auth, &[bytes])?;
        crate::native_files::write_private_atomic(
            &self.path,
            &serde_json::to_vec(ledger.records())?,
        )?;
        self.records = ledger.records().to_vec();
        *self.access_projection.get_mut().unwrap() = None;
        self.publish_access(files, ServiceAccess { ledger, ..access });
        Ok(())
    }
    pub async fn merge(
        &mut self,
        node: &mut NativeNetwork,
        files: &Arc<NativeFiles>,
        bundle: ServiceBundle,
    ) -> Result<(), ClientError> {
        // A rejected accompanying service head must never withhold a valid
        // management correction. Service changes themselves remain atomic.
        let current = self.snapshot(node).await?;
        let result = current.reconcile(node.anchor, &bundle)?;
        let (auth, ledger) = result.bundle.verify(node.anchor)?;
        let additions = &result.bundle.management[current.management.len()..];
        for (header, body) in additions {
            node.ingest_management_record(header, body.as_deref())
                .await?;
        }
        // This authority change is already durable even if publishing the
        // separate service file fails. Enforce it with the old saved policy.
        if self.records != ledger.records() {
            if !additions.is_empty() {
                self.publish_access(files, self.access(node).await?);
            }
            crate::native_files::write_private_atomic(
                &self.path,
                &serde_json::to_vec(ledger.records())?,
            )?;
            self.records = ledger.records().to_vec();
            *self.access_projection.get_mut().unwrap() = None;
        }
        self.publish_access(
            files,
            ServiceAccess {
                local: node.node_key.verifying_key(),
                auth,
                ledger,
            },
        );
        if let Some(error) = result.policy_error {
            return Err(error.into());
        }
        Ok(())
    }
}

pub(crate) async fn serve_policy(
    connection: iroh::endpoint::Connection,
    node: Arc<Mutex<NativeNetwork>>,
    services: Arc<Mutex<NativeServices>>,
    files: Arc<NativeFiles>,
    deadline: tokio::time::Instant,
    commits: tokio_util::task::TaskTracker,
) -> Result<(), ClientError> {
    let result = async {
        let admitted = {
            let node = node.lock().await;
            member_sync_admission(&node, &connection)?
        };
        let anchor = node.lock().await.anchor;
        let (local, known) = {
            let node = node.lock().await;
            (services.lock().await.snapshot(&node).await?.management, node.store.authorization().clone())
        };
        let (mut stream, remote) = tokio::time::timeout_at(deadline, async {
            let mut stream = crate::data_stream::DataStream::accept(&connection).await?;
            let remote = MemberSync::read_resuming(&mut stream, anchor, local, known, |page| {
                retain_member_page(&node, &services, &files, &admitted, &commits, page)
            })
            .await?;
            Ok::<_, std::io::Error>((stream, remote))
        })
        .await??;
        let mode = remote.mode();
        let response = {
            let _writer = NativeServices::lock_policy_writer(&services).await;
            let mut node = node.lock().await;
            require_current_member_sync_access(&node, &admitted)?;
            let mut services = services.lock().await;
            services.merge_member_sync(&mut node, &files, remote).await?;
            if mode == MemberSyncMode::Full {
                services.refresh_local_declarations(&node, &files).await?;
            }
            services.member_sync(&node, mode).await?
        };
        tokio::time::timeout_at(deadline, async {
            response.write_resuming(&mut stream).await?;
            stream.finish()
        })
        .await??;
        // FIN may still be queued behind other relay traffic. The requester
        // closes after saving the response; keep its original exchange budget.
        let _ = tokio::time::timeout_at(deadline, connection.closed()).await;
        Ok(())
    }
    .await;
    connection.close(0u32.into(), b"service policy exchange ended");
    result
}

#[derive(Clone)]
struct MemberSyncAdmission {
    proof: Arc<crate::admission_proof::BootstrapProof>,
    membership: MemberSyncMembership,
}

fn member_sync_admission(
    node: &NativeNetwork,
    connection: &iroh::endpoint::Connection,
) -> Result<MemberSyncAdmission, ClientError> {
    let proof = node
        .admission_gate()
        .proof_for(connection)
        .ok_or("member synchronization access revoked")?;
    let membership = MemberSyncMembership::capture(
        &node.store.authorization(),
        node.node_key.verifying_key(),
        connection.remote_id(),
    )
    .ok_or("member synchronization access revoked")?;
    Ok(MemberSyncAdmission { proof, membership })
}

fn require_current_member_sync_access(
    node: &NativeNetwork,
    admitted: &MemberSyncAdmission,
) -> Result<(), ClientError> {
    if node
        .admission_gate()
        .accepts_member_history(&admitted.proof)
        && admitted
            .membership
            .is_current(&node.store.authorization(), node.node_key.verifying_key())
    {
        Ok(())
    } else {
        Err("member synchronization access revoked".into())
    }
}

async fn retain_member_page(
    node: &Arc<Mutex<NativeNetwork>>,
    services: &Arc<Mutex<NativeServices>>,
    files: &Arc<NativeFiles>,
    admitted: &MemberSyncAdmission,
    commits: &tokio_util::task::TaskTracker,
    records: crate::service_protocol::ManagementRecords,
) -> std::io::Result<()> {
    let node = node.clone();
    let services = services.clone();
    let files = files.clone();
    let admitted = admitted.clone();
    commits
        .spawn(async move {
            let mut node = node.lock().await;
            require_current_member_sync_access(&node, &admitted)?;
            node.store.apply_batch(&records).await?;
            node.refresh_authorization();
            services.lock().await.refresh_access(&node, &files).await?;
            Ok::<_, ClientError>(())
        })
        .await
        .map_err(std::io::Error::other)?
        .map_err(|error| std::io::Error::other(error.to_string()))
}

pub(crate) async fn sync_member(
    connection: &iroh::endpoint::Connection,
    node: &Arc<Mutex<NativeNetwork>>,
    services: &Arc<Mutex<NativeServices>>,
    files: &Arc<NativeFiles>,
    mode: MemberSyncMode,
    deadline: tokio::time::Instant,
    commits: &tokio_util::task::TaskTracker,
) -> Result<(), ClientError> {
    let (snapshot, admitted, known) = {
        let _writer = NativeServices::lock_policy_writer(services).await;
        let node = node.lock().await;
        let admitted = member_sync_admission(&node, connection)?;
        let mut services = services.lock().await;
        if mode == MemberSyncMode::Full {
            services.refresh_local_declarations(&node, files).await?;
        }
        (services.member_sync(&node, mode).await?, admitted, node.store.authorization().clone())
    };
    let anchor = node.lock().await.anchor;
    let remote = tokio::time::timeout_at(
        deadline,
        snapshot.exchange_resuming(connection, anchor, known, |page| {
            retain_member_page(node, services, files, &admitted, commits, page)
        }),
    )
    .await??;
    let _writer = NativeServices::lock_policy_writer(services).await;
    let mut node = node.lock().await;
    require_current_member_sync_access(&node, &admitted)?;
    services
        .lock()
        .await
        .merge_member_sync(&mut node, files, remote)
        .await
}

pub(crate) async fn serve_guest(
    connection: crate::control_protocol::ControlOwner,
    node: Arc<Mutex<NativeNetwork>>,
    services: Arc<Mutex<NativeServices>>,
    files: Arc<NativeFiles>,
) -> Result<(), ClientError> {
    use crate::control_protocol::AuthenticatedControl;
    use crate::service_protocol::{GuestRequest, read_guest, write_guest};
    let result = async {
        let exchange = connection.accept_control_exchange().await?;
        let request: GuestRequest = read_guest(&exchange).await?;
        let writer = NativeServices::lock_policy_writer(&services).await;
        let node = node.lock().await;
        let mut state = services.lock().await;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        match request {
            GuestRequest::Redeem { invitation, token } => {
                let access = state.access_shared(&node)?;
                let status = access
                    .ledger
                    .guests()
                    .into_iter()
                    .find(|g| g.invitation == invitation)
                    .ok_or("unknown guest invitation")?;
                if status.issuer != node.node_key.verifying_key() {
                    return Err("wrong guest redemption node".into());
                }
                if access.ledger.redeem(
                    invitation,
                    &token,
                    peer,
                    &access.auth,
                    crate::service_policy::now(),
                )? {
                    state
                        .apply(
                            &node,
                            &files,
                            ServiceAction::BindGuest {
                                invitation,
                                guest: peer,
                            },
                        )
                        .await?;
                }
                let bundle = state.snapshot(&node).await?;
                drop(state);
                drop(node);
                drop(writer);
                bundle.send_guest_history(&exchange, invitation).await?;
            }
            GuestRequest::End { record } => {
                if !crate::service_policy::ServiceLedger::is_guest_end(&record, peer) {
                    return Err("invalid guest exit".into());
                }
                state.accept(&node, &files, record).await?;
                drop(state);
                drop(node);
                drop(writer);
                write_guest(&exchange, &json!({"saved_locally":true})).await?;
            }
        }
        exchange.finish_send().await?;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            connection.revocation_handle().closed(),
        )
        .await;
        Ok(())
    }
    .await;
    connection.close(0u32.into(), b"guest operation ended");
    result
}

impl crate::native_client::NativeClient {
    /// Stop this host's runtime and release its store without changing saved
    /// service settings. The owning host must unpublish the client first and
    /// open a new client to resume the node.
    pub async fn retire_runtime(&self) -> Result<(), ClientError> {
        crate::local_api::retire(self).await
    }

    pub async fn join_guest(
        path: impl AsRef<std::path::Path>,
        invitation: &GuestInvitation,
        bind: std::net::Ipv4Addr,
    ) -> Result<Self, ClientError> {
        Self::join_guest_with_resources(path, invitation, bind, Default::default()).await
    }
    pub async fn join_guest_with_resources(
        path: impl AsRef<std::path::Path>,
        invitation: &GuestInvitation,
        bind: std::net::Ipv4Addr,
        local: crate::resources::ResourceConfig,
    ) -> Result<Self, ClientError> {
        let ordinary = invitation.ordinary_contact()?;
        let config = crate::client_contact::import_contact(local, ordinary.bootstrap())?;
        let node = NativeNetwork::join(
            path,
            crate::manual_admission::ManualInvitation::decode(&ordinary.material_bytes()?)?,
        )
        .await?;
        node.save_resource_configuration(&config)?;
        crate::native_files::write_private(
            &node.directory.join("services.guest-invitation"),
            &invitation.encode()?,
        )?;
        Self::start(node, bind).await
    }

    pub async fn guest_status(&self) -> Result<Option<Value>, ClientError> {
        let client_runtime = self.runtime();
        let node = client_runtime.node.lock().await;
        let state = client_runtime.services.lock().await;
        let Some(invitation) = &state.guest else {
            return Ok(None);
        };
        let access = state.access_shared(&node)?;
        Ok(Some(access.guest_status(invitation)?))
    }
    pub async fn issue_guest(
        &self,
        provider: iroh::EndpointAddr,
        expires: u64,
    ) -> Result<GuestInvitation, ClientError> {
        self.issue_service_guest(provider, Service::Files, expires)
            .await
    }
    pub async fn issue_service_guest(
        &self,
        provider: iroh::EndpointAddr,
        service: Service,
        expires: u64,
    ) -> Result<GuestInvitation, ClientError> {
        let provider = crate::resources::bounded_contact_hint(
            provider, crate::client_invitation::MAX_CONTACT_ADDRESSES,
        );
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        if !service.guest_supported() {
            return Err("service guest adapter unavailable".into());
        }
        let created = crate::service_policy::now();
        if expires <= created {
            return Err("guest deadline must be in the future".into());
        }
        let _writer = NativeServices::lock_policy_writer(&client_runtime.services).await;
        let node = client_runtime.node.lock().await;
        let mut state = client_runtime.services.lock().await;
        let access = state.access_shared(&node)?;
        let provider_id = VerifyingKey::from_bytes(provider.id.as_bytes())?;
        if !access.ledger.rule(provider_id, service).rule.guests {
            return Err("guest sharing disabled by effective rule".into());
        }
        let token: [u8; 32] = rand::random();
        let id = state
            .apply(
                &node,
                &client_runtime.files,
                ServiceAction::InviteGuest {
                    provider: provider_id,
                    service,
                    token_hash: Hash::digest(token),
                    created,
                    expires,
                },
            )
            .await?;
        let record = state
            .records
            .iter()
            .find(|r| Hash::digest(r) == id)
            .ok_or("guest record was not saved")?
            .clone();
        let (issuer, bootstrap) = client_runtime.resources.invitation_contact()?;
        let invitation = GuestInvitation {
            anchor: node.anchor,
            issuer,
            provider,
            bootstrap,
            record,
            token,
        };
        invitation.encode()?;
        Ok(invitation)
    }
    pub async fn redeem_guest(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let invitation = client_runtime
            .services
            .lock()
            .await
            .guest
            .clone()
            .ok_or("not a guest invitation")?;
        let connection = client_runtime
            .resources
            .connect_control(invitation.issuer.clone(), crate::service_policy::GUEST_ALPN)
            .await?;
        let result = async {
            let exchange = connection.open_control_exchange().await?;
            crate::service_protocol::write_guest(
                &exchange,
                &crate::service_protocol::GuestRequest::Redeem {
                    invitation: invitation.id(),
                    token: invitation.token,
                },
            )
            .await?;
            let stage = client_runtime
                .node
                .lock()
                .await
                .store
                .admission_history_stage();
            let bundle = ServiceBundle::read_guest_history(
                &exchange,
                &invitation,
                stage.checkpoint().await,
                |checkpoint| {
                    let stage = stage.clone();
                    async move { stage.save(&checkpoint).await.map_err(std::io::Error::other) }
                },
            )
            .await?;
            exchange.finish_send().await?;
            let _writer = NativeServices::lock_policy_writer(&client_runtime.services).await;
            let mut node = client_runtime.node.lock().await;
            let mut state = client_runtime.services.lock().await;
            state
                .merge(&mut node, &client_runtime.files, bundle)
                .await?;
            let access = state.access_shared(&node)?;
            if !access.ledger.guest_access(
                VerifyingKey::from_bytes(invitation.provider.id.as_bytes())?,
                invitation.details()?.service,
                access.local,
                &access.auth,
                crate::service_policy::now(),
            ) {
                return Err("guest authorization incomplete".into());
            }
            stage
                .clear(Some((
                    crate::service_protocol::guest_history_binding(&invitation),
                    invitation.id(),
                )))
                .await?;
            Ok::<_, ClientError>(json!({"saved_locally":true}))
        }
        .await;
        connection.close(0u32.into(), b"guest redemption ended");
        result?;
        self.guest_status()
            .await?
            .ok_or_else(|| "guest state missing".into())
    }
    pub async fn end_guest(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let invitation = client_runtime
            .services
            .lock()
            .await
            .guest
            .clone()
            .ok_or("not a guest")?;
        let record = {
            let _writer = NativeServices::lock_policy_writer(&client_runtime.services).await;
            let node = client_runtime.node.lock().await;
            let mut state = client_runtime.services.lock().await;
            let access = state.access_shared(&node)?;
            let ended = access
                .ledger
                .guests()
                .into_iter()
                .find(|g| g.invitation == invitation.id())
                .is_some_and(|g| g.ended);
            if !ended {
                state
                    .apply(
                        &node,
                        &client_runtime.files,
                        ServiceAction::EndGuest {
                            invitation: invitation.id(),
                        },
                    )
                    .await?;
            }
            state
                .access_shared(&node)?
                .ledger
                .guest_end_record(invitation.id())
                .ok_or("guest exit record missing")?
        };
        let mut delivered = Vec::new();
        let mut targets = vec![&invitation.issuer];
        if invitation.provider.id != invitation.issuer.id {
            targets.push(&invitation.provider);
        }
        for address in targets {
            let result = async {
                let connection = client_runtime
                    .resources
                    .connect_control(address.clone(), crate::service_policy::GUEST_ALPN)
                    .await?;
                let result = async {
                    let exchange = connection.open_control_exchange().await?;
                    crate::service_protocol::write_guest(
                        &exchange,
                        &crate::service_protocol::GuestRequest::End {
                            record: record.clone(),
                        },
                    )
                    .await?;
                    exchange.finish_send().await?;
                    let reply: Value = crate::service_protocol::read_guest(&exchange).await?;
                    if reply["saved_locally"] != true {
                        return Err("guest exit was not acknowledged as saved".into());
                    }
                    Ok::<_, ClientError>(())
                }
                .await;
                connection.close(0u32.into(), b"guest exit ended");
                result
            }
            .await;
            delivered.push(json!({"node":address.id.to_string(),"saved":result.is_ok()}));
        }
        Ok(json!({"ended_locally":true,"delivery":delivered}))
    }
    pub async fn service_status(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let clipboard = client_runtime.clipboard.status_with_capability().await;
        let clipboard_capability = clipboard.capability;
        let node = client_runtime.node.lock().await;
        let state = client_runtime.services.lock().await;
        let access = state.access_shared(&node)?;
        let clipboard_guest = state
            .guest
            .as_ref()
            .map(GuestInvitation::details)
            .transpose()?
            .is_some_and(|scope| scope.service == Service::Clipboard);
        let terminal_guest = state.guest.as_ref().map(GuestInvitation::details).transpose()?
            .is_some_and(|scope| scope.service == Service::Terminal);
        let mut status = access.status(
            state.guest.as_ref(),
            if terminal_guest { false } else if clipboard_guest {
                clipboard_capability.read && clipboard_capability.write
            } else {
                true
            },
            if terminal_guest { false } else if clipboard_guest {
                clipboard.enabled
            } else {
                client_runtime.files.enabled()
            },
        )?;
        if state.guest.is_none() {
            status["services"]
                .as_array_mut()
                .ok_or("invalid service status")?
                .push(access.local_service_status(
                    Service::Clipboard,
                    clipboard_capability.read && clipboard_capability.write,
                    clipboard.enabled,
                ));
            for protocol in [Protocol::Tcp, Protocol::Udp] {
                let (master_enabled, enabled) = client_runtime.forwarding.provider_status(protocol);
                let mut row = access.local_service_status(protocol.service(), true, enabled);
                row["master_enabled"] = json!(master_enabled);
                status["services"]
                    .as_array_mut()
                    .ok_or("invalid service status")?
                    .push(row);
            }
            let web_configured = client_runtime.web.provider_enabled();
            status["services"]
                .as_array_mut()
                .ok_or("invalid service status")?
                .push(access.local_service_status(Service::Web, web_configured, web_configured));
            let terminal = client_runtime.terminal.status();
            status["services"].as_array_mut().ok_or("invalid service status")?.push(
                access.local_service_status(Service::Terminal, terminal["capable"] == true, terminal["enabled"] == true));
            let (capable, enabled) = client_runtime.desktop_input.capability();
            status["services"].as_array_mut().ok_or("invalid service status")?.push(
                access.local_service_status(Service::DesktopInput, capable, enabled));
        }
        Ok(status)
    }
    pub async fn set_service_rule(
        &self,
        provider: VerifyingKey,
        service: Service,
        previous: Option<Hash>,
        rule: ServiceRule,
    ) -> Result<Hash, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let _writer = NativeServices::lock_policy_writer(&client_runtime.services).await;
        let node = client_runtime.node.lock().await;
        client_runtime.services
            .lock()
            .await
            .apply(
                &node,
                &client_runtime.files,
                ServiceAction::SetRule {
                    provider,
                    service,
                    previous,
                    rule,
                },
            )
            .await
    }
    pub async fn revoke_guest(&self, invitation: Hash) -> Result<Hash, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let _writer = NativeServices::lock_policy_writer(&client_runtime.services).await;
        let node = client_runtime.node.lock().await;
        client_runtime.services
            .lock()
            .await
            .apply(&node, &client_runtime.files, ServiceAction::EndGuest { invitation })
            .await
    }
    pub async fn sync_services(&self, address: iroh::EndpointAddr) -> Result<Value, ClientError> {
        self.runtime()
            .sync_full_services(address, crate::resources::ContactClass::Foreground)
            .await?;
        Ok(json!({"saved_locally":true}))
    }
}

impl crate::native_client::NativeClientRuntime {
    pub(crate) async fn sync_full_services(
        &self,
        address: iroh::EndpointAddr,
        class: crate::resources::ContactClass,
    ) -> Result<(), ClientError> {
        self.require_ready()?;
        let deadline = self.resources.contact_deadline();
        let (connection, attempt) = self
            .resources
            .connect_data_attempt(
                address,
                crate::service_policy::POLICY_ALPN,
                class,
                deadline,
            )
            .await?;
        attempt.succeeded();
        let result = sync_member(
            &connection,
            &self.node,
            &self.services,
            &self.files,
            MemberSyncMode::Full,
            deadline.into(),
            &self.removal_commits,
        )
        .await;
        connection.close(0u32.into(), b"service policy exchange ended");
        result
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Header, SigningKey};
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn load_verifies_service_originals_against_the_committed_management_view() {
        let directory = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(NativeFiles::open(
            node.admission_gate().clone(),
            crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
            &node.directory,
            None,
        ).unwrap());
        services
            .apply(
                &node,
                &files,
                ServiceAction::Declare {
                    provider: node.node_key.verifying_key(),
                    service: Service::Files,
                    previous: None,
                    capable: true,
                    enabled: true,
                },
            )
            .await
            .unwrap();
        let reads = node.store.original_read_queries.load(Ordering::Relaxed);
        let reopened = NativeServices::load(&node).await.unwrap();
        assert_eq!(reopened.records, services.records);
        assert!(
            reopened
                .access_shared(&node)
                .unwrap()
                .ledger
                .declaration(node.node_key.verifying_key(), Service::Files)
                .unwrap()
                .enabled
        );
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            reads
        );
        let mut altered = services.records.clone();
        altered[0][50] ^= 1; // Alter the signed header, leaving valid JSON storage.
        crate::native_files::write_private_atomic(
            &services.path,
            &serde_json::to_vec(&altered).unwrap(),
        )
        .unwrap();
        assert!(
            NativeServices::load(&node).await.is_err(),
            "a warm management view must not authenticate altered service originals"
        );
        node.close().await;
    }

    async fn member_record(node: &mut NativeNetwork, member: VerifyingKey, remove: bool) {
        let body = vec![13; 1024 * 1024];
        let header = Header::<ManagementExtension>::builder().body(&body).build(
            &node.node_key,
            ManagementExtension {
                version: 1,
                log_id: rand::random(),
                group: GroupsExtensionArgs {
                    group_id: node.anchor.root,
                    dependencies: node.store.tips(),
                    action: if remove {
                        GroupAction::Remove {
                            member: GroupMember::Individual(member),
                        }
                    } else {
                        GroupAction::Add {
                            member: GroupMember::Individual(member),
                            access: Access::read(),
                        }
                    },
                },
            },
        );
        node.ingest_management_record(&header.encode(), Some(&body))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn shared_access_avoids_original_reads_and_tracks_policy_and_membership() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let peer = SigningKey::generate().verifying_key();
        member_record(&mut node, peer, false).await;
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(NativeFiles::open(
            node.admission_gate().clone(),
            crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
            &node.directory,
            None,
        ).unwrap());
        let local = node.node_key.verifying_key();
        let initial = services.access_shared(&node).unwrap();
        assert!(initial.member(peer));
        assert!(
            !initial.can_receive(peer),
            "membership alone cannot grant file access"
        );
        let granted = services
            .apply(
                &node,
                &files,
                ServiceAction::SetRule {
                    provider: local,
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        allowed: [peer].into(),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        let warm = services.access_shared(&node).unwrap();
        assert!(warm.can_receive(peer));

        let before = node.store.original_read_queries.load(Ordering::Relaxed);
        for _ in 0..4 {
            // The former access path, retained for actual outbound bundles.
            services
                .snapshot(&node)
                .await
                .unwrap()
                .verify(node.anchor)
                .unwrap();
        }
        let former = node.store.original_read_queries.load(Ordering::Relaxed) - before;
        assert_eq!(former, 4);
        let before = node.store.original_read_queries.load(Ordering::Relaxed);
        for _ in 0..128 {
            let current = services.access_shared(&node).unwrap();
            assert!(
                Arc::ptr_eq(&warm, &current),
                "polling must not clone the authorization graph"
            );
            assert!(current.can_receive(peer));
        }
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            before
        );

        services
            .apply(
                &node,
                &files,
                ServiceAction::SetRule {
                    provider: warm.local,
                    service: Service::Files,
                    previous: Some(granted),
                    rule: ServiceRule {
                        allowed: [peer].into(),
                        denied: [peer].into(),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        let denied = services.access_shared(&node).unwrap();
        assert!(!Arc::ptr_eq(&warm, &denied));
        assert!(!denied.can_receive(peer));
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            before
        );
        member_record(&mut node, peer, true).await;
        // The public ingest operation independently reads back its committed
        // original. Count projection reads after that write has completed.
        let after_commit = node.store.original_read_queries.load(Ordering::Relaxed);
        let removed = services.access_shared(&node).unwrap();
        assert!(!Arc::ptr_eq(&denied, &removed));
        assert!(!removed.member(peer));
        assert!(denied.member(peer), "previous snapshots remain immutable");
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            after_commit
        );
        eprintln!(
            "SERVICE_PROJECTION former_polls=4 original_queries={former} shared_polls=128 original_queries=0 shared_graph=true policy_and_membership_invalidate=true"
        );
        node.close().await;
    }

    #[tokio::test]
    async fn shared_access_keeps_guest_expiry_live_without_rebuilding_history() {
        let directory = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(NativeFiles::open(
            node.admission_gate().clone(),
            crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
            &node.directory,
            None,
        ).unwrap());
        let local = node.node_key.verifying_key();
        let guest = SigningKey::generate().verifying_key();
        services
            .apply(
                &node,
                &files,
                ServiceAction::SetRule {
                    provider: local,
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        guests: true,
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        let created = crate::service_policy::now();
        let expires = created + 2;
        let invitation = services
            .apply(
                &node,
                &files,
                ServiceAction::InviteGuest {
                    provider: local,
                    service: Service::Files,
                    token_hash: Hash::digest([17; 32]),
                    created,
                    expires,
                },
            )
            .await
            .unwrap();
        services
            .apply(
                &node,
                &files,
                ServiceAction::BindGuest { invitation, guest },
            )
            .await
            .unwrap();
        let live = services.access_shared(&node).unwrap();
        assert!(live.can_receive(guest));
        assert!(!services.access_refresh_due(&node));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while crate::service_policy::now() < expires {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let expired = services.access_shared(&node).unwrap();
        assert!(Arc::ptr_eq(&live, &expired));
        assert!(!expired.can_receive(guest));
        assert!(services.access_refresh_due(&node));
        services.refresh_access(&node, &files).await.unwrap();
        assert!(!services.access_refresh_due(&node));
        services
            .apply(&node, &files, ServiceAction::EndGuest { invitation })
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(
            &expired,
            &services.access_shared(&node).unwrap()
        ));
        node.close().await;
    }

    #[tokio::test]
    async fn equal_record_counts_do_not_reuse_another_networks_authorization() {
        let directory = tempfile::tempdir().unwrap();
        let source = NativeNetwork::create(directory.path().join("source"))
            .await
            .unwrap();
        let destination = NativeNetwork::create(directory.path().join("destination"))
            .await
            .unwrap();
        assert_eq!(
            source.store.applied_count(),
            destination.store.applied_count()
        );
        let services = NativeServices::load(&source).await.unwrap();
        let first = services.access_shared(&source).unwrap();
        let second = services.access_shared(&destination).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.local, destination.node_key.verifying_key());
        assert!(!second.member(first.local));
        source.close().await;
        destination.close().await;
    }
}

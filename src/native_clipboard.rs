//! Current-entry clipboard relay on node-owned member streams.
use crate::{
    clipboard::{
        self, ClipboardError, ClipboardStatus, ENTRY_TTL, EntryRef, EntryVersion, FileReceipt,
        Format, HostRevision, LocalCurrent, OPERATION_TIMEOUT, Offer, PASTE_TIMEOUT, Reply,
        Request, WireVersion, sanitize_clipboard_error,
    },
    clipboard_files::{self, ScannedSelection, SelectionRoots},
    data_stream::{CHUNK_BYTES, DataStream},
    native_client::{ClientError, NativeClient, NativeClientRuntime},
    native_file_transfer::NativeFiles,
    native_member_services::{MemberService, ServiceTransport},
    native_network::NativeNetwork,
    native_services::NativeServices,
    resources::ResourceEndpoint,
    service_policy::{Service, ServiceAccess},
    system_clipboard::{
        self, DelayedEntry, FileAccess, FileChunk, PasteLease, PeerPermit, RelayHost,
        RenderRequest, Snapshot, SourceRead,
    },
};
use futures_util::{StreamExt, stream};
use iroh::EndpointAddr;
use p2panda_core::VerifyingKey;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex as SyncMutex, OnceLock, Weak},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify, Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

const FILE_CHUNK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PASTE_LEASES: usize = 4;
const MAX_FILE_STREAMS: usize = 8;

struct PublishedSelection {
    key: EntryRef,
    roots: SelectionRoots,
    scanned: OnceLock<Result<Arc<ScannedSelection>, ClipboardError>>,
}

impl PublishedSelection {
    async fn scanned(self: &Arc<Self>) -> Result<Arc<ScannedSelection>, ClipboardError> {
        if let Some(scanned) = self.scanned.get() {
            return scanned.clone();
        }
        let selection = self.clone();
        // Keep the initialization in the blocking task. A timed-out caller
        // must not start a parallel crawl on the same held directory handles.
        tokio::task::spawn_blocking(move || {
            selection
                .scanned
                .get_or_init(|| clipboard_files::scan_selection(&selection.roots).map(Arc::new))
                .clone()
        })
        .await
        .map_err(|_| ClipboardError::SourceUnavailable)?
    }
}

struct PastePin {
    selection: Arc<PublishedSelection>,
    permit: Arc<PeerPermit>,
}

struct RelayState {
    status: ClipboardStatus,
    local: LocalCurrent,
    access: Option<Arc<ServiceAccess>>,
    source_cancel: CancellationToken,
    current_files: Option<Arc<PublishedSelection>>,
    paste_pins: Vec<Weak<PastePin>>,
    permits: BTreeMap<VerifyingKey, Arc<PeerPermit>>,
    latest: BTreeMap<VerifyingKey, EntryVersion>,
    pending: Option<(Arc<DelayedEntry>, HostRevision)>,
    installed: Option<Arc<DelayedEntry>>,
}

impl RelayState {
    fn record_failure(&mut self, error: ClipboardError) {
        self.status.failed += 1;
        self.status.last_error = Some(sanitize_clipboard_error(error.diagnostic_summary()));
    }

    fn record_error_only(&mut self, error: ClipboardError) {
        self.status.last_error = Some(sanitize_clipboard_error(error.diagnostic_summary()));
    }
}

struct Session {
    host: Arc<RelayHost>,
    node: Arc<Mutex<NativeNetwork>>,
    services: Arc<Mutex<NativeServices>>,
    resources: Arc<ResourceEndpoint>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
}

struct Running {
    session: Arc<Session>,
    task: JoinHandle<()>,
}

pub(crate) struct NativeClipboard {
    state: SyncMutex<RelayState>,
    running: SyncMutex<Option<Running>>,
    setup: Mutex<()>,
    receiving: Semaphore,
    file_streams: Semaphore,
    paste_leases: Semaphore,
    gate: crate::admission_gate::AdmissionGate,
    files: Arc<NativeFiles>,
}

pub(crate) struct ClipboardOwner(pub Arc<NativeClipboard>);
impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        self.0.stop_now();
    }
}

impl NativeClipboard {
    pub fn new(
        gate: crate::admission_gate::AdmissionGate,
        local: VerifyingKey,
        files: Arc<NativeFiles>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: SyncMutex::new(RelayState {
                status: ClipboardStatus::new(system_clipboard::capability()),
                local: LocalCurrent::new(local, rand::random()),
                access: None,
                source_cancel: CancellationToken::new(),
                current_files: None,
                paste_pins: Vec::new(),
                permits: BTreeMap::new(),
                latest: BTreeMap::new(),
                pending: None,
                installed: None,
            }),
            running: SyncMutex::new(None),
            setup: Mutex::new(()),
            receiving: Semaphore::new(8),
            file_streams: Semaphore::new(MAX_FILE_STREAMS),
            paste_leases: Semaphore::new(MAX_PASTE_LEASES),
            gate,
            files,
        })
    }

    pub fn status(&self) -> ClipboardStatus {
        let state = self.state.lock().unwrap();
        let mut status = state.status.clone();
        let live = state.installed.as_ref().map_or_else(
            || state.local.offer(Instant::now()).is_some(),
            |entry| entry.apply(|| Ok(())).is_ok(),
        );
        if !live {
            status.current_formats.clear();
        }
        status
    }

    pub fn enforce_access(&self, access: &ServiceAccess) {
        let peers = access.auth.nodes().into_iter().map(|(peer, _)| peer).chain(
            access
                .ledger
                .guests()
                .into_iter()
                .filter_map(|guest| guest.guest),
        );
        let denied: std::collections::HashSet<_> = peers
            .filter(|peer| !clipboard::permitted(access, *peer))
            .map(|peer| *peer.as_bytes())
            .collect();
        let guests = access.guest_pairs_for(Service::Clipboard);
        for alpn in clipboard::CLIPBOARD_ALPNS {
            self.gate
                .update_service_policy(alpn, guests.clone(), denied.clone());
        }

        let access = Arc::new(access.clone());
        let mut state = self.state.lock().unwrap();
        state.access = Some(access.clone());
        state.permits.retain(|_, permit| permit.update(&access));
        let RelayState {
            latest,
            permits,
            pending,
            installed,
            status,
            ..
        } = &mut *state;
        let source_revoked = |source: VerifyingKey| {
            !permits.contains_key(&source)
                || !system_clipboard::source_allows(&access, source, Service::Clipboard)
        };
        latest.retain(|peer, _| !source_revoked(*peer));
        let mut clear_retired = false;
        if pending
            .as_ref()
            .is_some_and(|(entry, _)| source_revoked(entry.key.source))
            && let Some((entry, _)) = pending.take()
        {
            entry.retire();
            clear_retired = true;
        }
        if installed
            .as_ref()
            .is_some_and(|entry| source_revoked(entry.key.source))
        {
            if let Some(entry) = installed.take() {
                entry.retire();
            }
            status.current_formats.clear();
            clear_retired = true;
        }
        if clear_retired && let Some(session) = self.session() {
            session.host.clear_retired();
        }
    }

    fn stop_now(&self) {
        let mut state = self.state.lock().unwrap();
        state.status.enabled = false;
        state.status.current_formats.clear();
        state.local.retire();
        state.source_cancel.cancel();
        state.current_files = None;
        state.paste_pins.clear();
        if let Some((pending, _)) = state.pending.take() {
            pending.retire();
        }
        if let Some(installed) = state.installed.take() {
            installed.retire();
        }
        for permit in std::mem::take(&mut state.permits).into_values() {
            permit.revoke();
        }
        state.latest.clear();
        if let Some(running) = self.running.lock().unwrap().as_ref() {
            running.session.cancel.cancel();
            running.session.host.clear_retired();
        }
    }

    pub async fn close(&self) {
        self.stop_now();
        let _setup = self.setup.lock().await;
        self.close_locked().await;
    }

    async fn close_locked(&self) {
        self.stop_now();
        let running = self.running.lock().unwrap().take();
        if let Some(Running { session, task }) = running {
            let _ = task.await;
            session.host.close().await;
        }
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.running
            .lock()
            .unwrap()
            .as_ref()
            .map(|state| state.session.clone())
    }

    fn permitted(
        &self,
        access: Arc<ServiceAccess>,
        peer: VerifyingKey,
    ) -> Result<Arc<PeerPermit>, ClipboardError> {
        if !access.can_contact_service(Service::Clipboard, peer)
            || !clipboard::permitted(&access, peer)
        {
            return Err(ClipboardError::Denied);
        }
        let mut state = self.state.lock().unwrap();
        if !state.status.enabled {
            return Err(ClipboardError::Disabled);
        }
        Ok(state
            .permits
            .entry(peer)
            .or_insert_with(|| Arc::new(PeerPermit::new(peer, access)))
            .clone())
    }

    async fn current_access(
        &self,
        session: &Session,
    ) -> Result<Arc<ServiceAccess>, ClipboardError> {
        if session.cancel.is_cancelled() {
            return Err(ClipboardError::Stopped);
        }
        if let Ok(node) = session.node.try_lock()
            && let Ok(services) = session.services.try_lock()
        {
            if session.cancel.is_cancelled() {
                return Err(ClipboardError::Stopped);
            }
            let access = services
                .access_shared(&node)
                .map_err(|_| ClipboardError::Denied)?;
            self.state.lock().unwrap().access = Some(access.clone());
            return Ok(access);
        }
        if let Some(access) = self.state.lock().unwrap().access.clone() {
            return Ok(access);
        }
        let node = session.node.lock().await;
        let services = session.services.lock().await;
        if session.cancel.is_cancelled() {
            return Err(ClipboardError::Stopped);
        }
        let access = services
            .access_shared(&node)
            .map_err(|_| ClipboardError::Denied)?;
        self.state.lock().unwrap().access = Some(access.clone());
        Ok(access)
    }

    async fn authority(
        &self,
        session: &Session,
        peer: VerifyingKey,
    ) -> Result<Arc<PeerPermit>, ClipboardError> {
        let access = self.current_access(session).await?;
        self.permitted(access, peer)
    }

    async fn monitor(
        self: Arc<Self>,
        session: Arc<Session>,
        mut changes: watch::Receiver<Snapshot>,
        mut renders: mpsc::Receiver<RenderRequest>,
    ) {
        let mut tasks = JoinSet::new();
        let mut notification: Option<tokio::task::AbortHandle> = None;
        let mut expiry = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                biased;
                _ = session.cancel.cancelled() => break,
                Some(render) = renders.recv() => {
                    let relay = self.clone();
                    let session = session.clone();
                    tasks.spawn(async move { relay.render(&session, render).await; });
                }
                updated = changes.changed() => {
                    if updated.is_err() { break; }
                    let change = changes.borrow_and_update().clone();
                    if change.owned { continue; }
                    if let Some(previous) = notification.take() { previous.abort(); }
                    let relay = self.clone();
                    let session = session.clone();
                    // The STA can ask us to render while its command queue has
                    // a pending roots read. Never await that queue in this loop.
                    notification = Some(tasks.spawn(async move {
                        let roots = if change.formats.contains(&Format::FileSelection) {
                            match session.host.read_file_roots(change.revision).await {
                                Ok(roots) => tokio::task::spawn_blocking(move || SelectionRoots::pin(roots))
                                    .await.unwrap_or(Err(ClipboardError::SourceUnavailable)).map(Some),
                                Err(error) => Err(error),
                            }
                        } else { Ok(None) };
                        if let Some(entry) = relay.local_changed(&session, change, roots) {
                            relay.notify(&session, entry).await;
                        }
                    }));
                }
                _ = expiry.tick() => {
                    let mut state = self.state.lock().unwrap();
                    if state.local.offer(Instant::now()).is_none() {
                        state.current_files = None;
                    }
                }
                _ = session.wake.notified() => {
                    let relay = self.clone();
                    let session = session.clone();
                    tasks.spawn(async move {
                        let peers = relay.participants(&session).await;
                        stream::iter(peers).for_each_concurrent(None, |permit| {
                            relay.refresh_current(&session, permit)
                        }).await;
                    });
                }
                _ = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        tasks.shutdown().await;
    }

    fn local_changed(
        &self,
        session: &Session,
        mut snapshot: Snapshot,
        file_roots: Result<Option<SelectionRoots>, ClipboardError>,
    ) -> Option<EntryRef> {
        let mut state = self.state.lock().unwrap();
        if !state.status.enabled || !session.host.still_current(snapshot.revision) {
            return None;
        }
        let roots = match file_roots {
            Ok(roots) => roots,
            Err(error) => {
                snapshot
                    .formats
                    .retain(|format| *format != Format::FileSelection);
                state.record_failure(error);
                None
            }
        };
        if state
            .pending
            .as_ref()
            .is_some_and(|(_, expected)| *expected != snapshot.revision)
            && let Some((entry, _)) = state.pending.take()
        {
            entry.retire();
        }
        if let Some(entry) = state.installed.take() {
            entry.detach();
        }
        state.source_cancel.cancel();
        state.source_cancel = CancellationToken::new();
        let now = Instant::now();
        state.status.current_formats = snapshot.formats.clone();
        let published = state
            .local
            .publish(snapshot.revision, snapshot.formats, now);
        state.current_files = published.zip(roots).map(|(key, roots)| {
            Arc::new(PublishedSelection {
                key,
                roots,
                scanned: OnceLock::new(),
            })
        });
        published
    }

    fn backing(
        &self,
        session: &Session,
        entry: EntryRef,
        format: Option<Format>,
    ) -> Result<(HostRevision, CancellationToken), ClipboardError> {
        let state = self.state.lock().unwrap();
        let revision = state
            .local
            .backing(entry, Instant::now())
            .ok_or(ClipboardError::Gone)?;
        if !session.host.still_current(revision) {
            return Err(ClipboardError::Gone);
        }
        if format.is_some_and(|format| !state.local.advertises(format)) {
            return Err(ClipboardError::Unsupported);
        }
        Ok((revision, state.source_cancel.clone()))
    }

    async fn participants(&self, session: &Session) -> Vec<Arc<PeerPermit>> {
        let Ok(access) = self.current_access(session).await else {
            return Vec::new();
        };
        let members = access.auth.nodes().into_iter().map(|(peer, _)| peer);
        let guests = access
            .guest_pairs_for(Service::Clipboard)
            .into_iter()
            .filter_map(|(peer, _)| VerifyingKey::from_bytes(&peer).ok());
        members
            .chain(guests)
            .filter(|peer| *peer != access.local)
            .filter_map(|peer| self.permitted(access.clone(), peer).ok())
            .collect()
    }

    async fn notify(&self, session: &Session, entry: EntryRef) {
        let peers = self.participants(session).await;
        stream::iter(peers)
            .for_each_concurrent(None, |permit| self.announce(session, entry, permit))
            .await;
    }

    async fn announce(&self, session: &Session, entry: EntryRef, permit: Arc<PeerPermit>) {
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        let result = bounded(session, &permit.cancel, deadline, async {
            let (connection, mut stream, version) = outgoing(session, &permit).await?;
            if self
                .current_offer(
                    session,
                    &permit,
                    &session
                        .host
                        .formats()
                        .into_iter()
                        .filter(|format| version.supports(*format))
                        .collect::<Vec<_>>(),
                )?
                .is_none_or(|offer| offer.entry != entry.version)
            {
                return Err(ClipboardError::Gone);
            }
            permit.apply(|| Ok(()))?;
            clipboard::send(
                &mut stream,
                &Request::Changed {
                    entry: entry.version,
                },
            )
            .await?;
            if let Err(error) = self.finish_source(session, entry, &permit, &mut stream) {
                stream.cancel();
                return Err(error);
            }
            let response = clipboard::receive(&mut stream).await;
            connection.end(b"clipboard notification read");
            match response? {
                Reply::Observed => Ok(()),
                Reply::Unavailable { reason } => Err(reason),
                _ => Err(ClipboardError::Protocol),
            }
        })
        .await;
        match result {
            Ok(()) => self.state.lock().unwrap().status.announced += 1,
            Err(ClipboardError::Gone | ClipboardError::Stopped) => {}
            Err(
                ClipboardError::Disabled | ClipboardError::Unsupported | ClipboardError::Denied,
            ) => {}
            Err(error) => self.state.lock().unwrap().record_failure(error),
        }
    }

    pub async fn receive(
        self: &Arc<Self>,
        connection: ServiceTransport,
    ) -> Result<(), ClipboardError> {
        let control_slot = self
            .receiving
            .try_acquire()
            .map_err(|_| ClipboardError::Busy)?;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())
            .map_err(|_| ClipboardError::Denied)?;
        let session = self.session();
        let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
        let setup = tokio::time::timeout_at(deadline, async {
            let mut stream = connection
                .stream(false)
                .await
                .map_err(|_| ClipboardError::Transport)?;
            let hello = clipboard::read_hello(&mut stream).await;
            let version = hello
                .as_ref()
                .map(WireVersion::negotiate)
                .unwrap_or(WireVersion::Text)
                .limited_by(connection.clipboard_transport_version());
            let permit = match (hello, &session) {
                (Ok(_), Some(session)) => self.authority(session, peer).await,
                (Ok(_), None) => Err(ClipboardError::Disabled),
                (Err(error), _) => Err(error),
            };
            let ready = permit
                .as_ref()
                .map_err(|error| *error)
                .and_then(|permit| permit.apply(|| Ok(())));
            let mut formats = session
                .as_ref()
                .map(|session| session.host.formats())
                .unwrap_or_default();
            formats.retain(|format| version.supports(*format));
            if let Err(error) = clipboard::write_ready(&mut stream, ready, &formats, version).await
            {
                finish(&mut stream)?;
                connection.drain_legacy_before(deadline).await;
                return Err(error);
            }
            let session = session.clone().ok_or(ClipboardError::Disabled)?;
            let permit = permit?;
            let request = bounded(&session, &permit.cancel, deadline.into_std(), async {
                let request = clipboard::receive(&mut stream).await?;
                if !matches!(
                    request,
                    Request::BeginPaste { .. } | Request::FetchFile { .. }
                ) {
                    clipboard::expect_end(&mut stream).await?;
                }
                Ok(request)
            })
            .await?;
            Ok((session, permit, formats, version, stream, request))
        })
        .await
        .unwrap_or(Err(ClipboardError::Transport))?;

        let (session, permit, formats, version, mut stream, request) = setup;
        if matches!(
            request,
            Request::FetchFile { .. } | Request::BeginPaste { .. } | Request::CheckSelection { .. }
        ) && (version != WireVersion::Files || !formats.contains(&Format::FileSelection))
        {
            return refuse_request(
                &connection,
                &mut stream,
                deadline,
                ClipboardError::Unsupported,
            )
            .await;
        }
        if let Request::BeginPaste { entry } = request {
            // Leases have their own budget so they cannot occupy all render/request slots.
            drop(control_slot);
            let result = self
                .serve_paste(&session, &permit, entry, &mut stream)
                .await;
            connection
                .drain_legacy_before(tokio::time::Instant::now() + OPERATION_TIMEOUT)
                .await;
            return result;
        }
        if let Request::FetchFile { entry, index } = request {
            drop(control_slot);
            let Ok(_file_slot) = self.file_streams.try_acquire() else {
                return refuse_request(&connection, &mut stream, deadline, ClipboardError::Busy)
                    .await;
            };
            let response = self
                .serve_fetch_file(&session, &permit, entry, index, &mut stream)
                .await;
            connection
                .drain_legacy_before(tokio::time::Instant::now() + OPERATION_TIMEOUT)
                .await;
            return response;
        }

        let mut follow_up = None;
        let outcome = tokio::time::timeout_at(deadline, async {
            match request {
                Request::Changed { entry } => {
                    let reservation = self.reserve_remote(&session, &permit, entry, None);
                    let response = match &reservation {
                        Ok(_) => Reply::Observed,
                        Err(ClipboardError::Gone)
                            if self.state.lock().unwrap().latest.get(&peer) == Some(&entry) =>
                        {
                            Reply::Observed
                        }
                        Err(error) => (*error).into(),
                    };
                    follow_up = reservation.ok();
                    clipboard::send(&mut stream, &response).await?;
                    finish(&mut stream)?;
                }
                Request::Current => {
                    let response = match self.current_offer(&session, &permit, &formats) {
                        Ok(offer) => Reply::Current { offer },
                        Err(error) => error.into(),
                    };
                    let result = bounded(&session, &permit.cancel, deadline.into_std(), async {
                        permit.apply(|| Ok(()))?;
                        clipboard::send(&mut stream, &response).await?;
                        if let Reply::Current { offer: Some(offer) } = &response {
                            let local = self.state.lock().unwrap().local.source();
                            self.finish_source(
                                &session,
                                EntryRef {
                                    source: local,
                                    version: offer.entry,
                                },
                                &permit,
                                &mut stream,
                            )
                        } else {
                            permit.apply(|| finish(&mut stream))
                        }
                    })
                    .await;
                    if let Err(error) = result {
                        stream.cancel();
                        return Err(error);
                    }
                }
                Request::CheckSelection { entry } => {
                    let result = self.file_selection(&session, &permit, entry);
                    let response = match result {
                        Ok(_) => Reply::SelectionVisible,
                        Err(error) => error.into(),
                    };
                    clipboard::send(&mut stream, &response).await?;
                    permit.apply(|| finish(&mut stream))?;
                }
                Request::Fetch { entry, format } => {
                    if !formats.contains(&format) {
                        clipboard::send(&mut stream, &Reply::from(ClipboardError::Unsupported))
                            .await?;
                        finish(&mut stream)?;
                        connection.drain_legacy_before(deadline).await;
                        return Err(ClipboardError::Unsupported);
                    }
                    let response = if format == Format::FileSelection {
                        self.serve_file_manifest(
                            &session,
                            &permit,
                            entry,
                            deadline.into_std(),
                            &mut stream,
                        )
                        .await
                    } else {
                        let entry = EntryRef {
                            source: self.state.lock().unwrap().local.source(),
                            version: entry,
                        };
                        self.serve_fetch(
                            &session,
                            &permit,
                            entry,
                            format,
                            deadline.into_std(),
                            &mut stream,
                        )
                        .await
                    };
                    if let Err(error) = response {
                        self.state.lock().unwrap().record_failure(error);
                        return Err(error);
                    }
                }
                Request::FetchFile { .. } | Request::BeginPaste { .. } => unreachable!(),
            }
            connection.drain_legacy_before(deadline).await;
            Ok(())
        })
        .await
        .unwrap_or(Err(ClipboardError::Transport));
        drop(control_slot);
        if let Some((delayed, expected, started)) = follow_up {
            self.get_current(&session, &permit, delayed, expected, started)
                .await;
        }
        outcome
    }

    fn current_offer(
        &self,
        session: &Session,
        permit: &PeerPermit,
        formats: &[Format],
    ) -> Result<Option<Offer>, ClipboardError> {
        let state = self.state.lock().unwrap();
        permit.apply(|| {
            let local = &state.local;
            Ok(local.offer(Instant::now()).and_then(|mut offer| {
                offer.formats.retain(|format| formats.contains(format));
                let key = EntryRef {
                    source: local.source(),
                    version: offer.entry,
                };
                (!offer.formats.is_empty()
                    && local
                        .backing(key, Instant::now())
                        .is_some_and(|revision| session.host.still_current(revision)))
                .then_some(offer)
            }))
        })
    }

    // An entry or permit retired before the final record boundary cannot
    // generate a clean FIN. Receiver delivery commits only after that FIN.
    fn finish_source(
        &self,
        session: &Session,
        entry: EntryRef,
        permit: &PeerPermit,
        stream: &mut DataStream,
    ) -> Result<(), ClipboardError> {
        let state = self.state.lock().unwrap();
        let revision = state
            .local
            .backing(entry, Instant::now())
            .ok_or(ClipboardError::Gone)?;
        permit.apply(|| {
            if session.cancel.is_cancelled() || !session.host.still_current(revision) {
                return Err(ClipboardError::Gone);
            }
            finish(stream)
        })
    }

    async fn serve_fetch(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryRef,
        format: Format,
        deadline: Instant,
        stream: &mut DataStream,
    ) -> Result<(), ClipboardError> {
        let read = bounded(session, &permit.cancel, deadline, async {
            let (revision, cancel) = self.backing(session, entry, Some(format))?;
            let request = SourceRead {
                revision,
                format,
                permit: permit.clone(),
                cancel: cancel.clone(),
            };
            let body = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(ClipboardError::Gone),
                result = self.source_body(session, permit, entry, request) => result,
            }?;
            Ok((body, cancel))
        })
        .await;
        let (body, source) = match read {
            Ok(read) => read,
            Err(error) => {
                self.state.lock().unwrap().record_failure(error);
                clipboard::send(stream, &Reply::from(error)).await?;
                return finish(stream);
            }
        };
        let result = bounded(session, &permit.cancel, deadline, async {
            tokio::select! {
                biased;
                _ = source.cancelled() => Err(ClipboardError::Gone),
                result = async {
                    clipboard::write_body(stream, format, &body, |bytes| {
                        self.state.lock().unwrap().status.body_bytes += bytes as u64;
                    }).await?;
                    self.finish_source(session, entry, permit, stream)
                } => result,
            }
        })
        .await;
        if let Err(error) = result {
            stream.cancel();
            return Err(error);
        }
        {
            let mut state = self.state.lock().unwrap();
            state.status.served += 1;
        }
        Ok(())
    }

    fn file_selection(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
    ) -> Result<Arc<PublishedSelection>, ClipboardError> {
        let mut state = self.state.lock().unwrap();
        permit.apply(|| Ok(()))?;
        let key = EntryRef {
            source: state.local.source(),
            version: entry,
        };
        if let Some(selection) = Self::current_file_selection(&state, session, key) {
            return Ok(selection);
        }
        state.paste_pins.retain(|pin| pin.strong_count() != 0);
        state
            .paste_pins
            .iter()
            .filter_map(Weak::upgrade)
            .find(|pin| Arc::ptr_eq(&pin.permit, permit) && pin.selection.key == key)
            .map(|pin| pin.selection.clone())
            .ok_or(ClipboardError::Gone)
    }

    fn current_file_selection(
        state: &RelayState,
        session: &Session,
        key: EntryRef,
    ) -> Option<Arc<PublishedSelection>> {
        state
            .current_files
            .as_ref()
            .filter(|selection| {
                selection.key == key
                    && state
                        .local
                        .backing(key, Instant::now())
                        .is_some_and(|revision| session.host.still_current(revision))
            })
            .cloned()
    }

    fn pin_paste(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
    ) -> Result<Arc<PastePin>, ClipboardError> {
        let mut state = self.state.lock().unwrap();
        permit.apply(|| Ok(()))?;
        let key = EntryRef {
            source: state.local.source(),
            version: entry,
        };
        let selection =
            Self::current_file_selection(&state, session, key).ok_or(ClipboardError::Gone)?;
        state.paste_pins.retain(|pin| pin.strong_count() != 0);
        let pin = Arc::new(PastePin {
            selection,
            permit: permit.clone(),
        });
        state.paste_pins.push(Arc::downgrade(&pin));
        Ok(pin)
    }

    async fn serve_paste(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
        stream: &mut DataStream,
    ) -> Result<(), ClipboardError> {
        let setup = self
            .paste_leases
            .try_acquire()
            .map_err(|_| ClipboardError::Busy)
            .and_then(|slot| {
                self.pin_paste(session, permit, entry)
                    .map(|pin| (slot, pin))
            });
        let (_slot, pin) = match setup {
            Ok(value) => value,
            Err(error) => {
                tokio::time::timeout(OPERATION_TIMEOUT, async {
                    clipboard::send(stream, &Reply::from(error)).await?;
                    finish(stream)
                })
                .await
                .map_err(|_| ClipboardError::Transport)??;
                return Err(error);
            }
        };
        let result = bounded(
            session,
            &permit.cancel,
            Instant::now() + PASTE_TIMEOUT,
            async {
                clipboard::send(stream, &Reply::PastePinned).await?;
                // Client FIN is EndOperation; cancellation or disconnect also drops the pin.
                expect_paste_end(stream).await
            },
        )
        .await;
        drop(pin);
        if result.is_err() {
            stream.cancel();
        } else {
            finish(stream)?;
        }
        result
    }

    /// Serves the lightweight file-selection manifest under `Clipboard` authority
    /// without reading any file body bytes or requiring `Service::Files`.
    async fn serve_file_manifest(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
        deadline: Instant,
        stream: &mut DataStream,
    ) -> Result<(), ClipboardError> {
        let wire = bounded(session, &permit.cancel, deadline, async {
            permit.apply(|| Ok(()))?;
            let selection = self.file_selection(session, permit, entry)?;
            let wire = selection.scanned().await?.manifest().to_wire()?;
            self.file_selection(session, permit, entry)?;
            Ok(wire)
        })
        .await;
        let wire = match wire {
            Ok(bytes) => bytes,
            Err(error) => {
                self.state.lock().unwrap().record_failure(error);
                clipboard::send(stream, &Reply::from(error)).await?;
                return finish(stream);
            }
        };
        let result = bounded(session, &permit.cancel, deadline, async {
            // Manifest metadata is not file body bytes; keep body_bytes == 0.
            clipboard::write_body(stream, Format::FileSelection, &wire, |_| {}).await?;
            self.file_selection(session, permit, entry)?;
            permit.apply(|| finish(stream))
        })
        .await;
        if let Err(error) = result {
            stream.cancel();
            return Err(error);
        }
        Ok(())
    }

    /// Streams one file's bytes from a retained clipboard file selection.
    /// Enforces BOTH live `Clipboard` authority and live `Service::Files` authority
    /// plus `files.enabled()` before starting and on every chunk.
    async fn serve_fetch_file(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
        index: u32,
        stream: &mut DataStream,
    ) -> Result<(), ClipboardError> {
        let authorize = || -> Result<(), ClipboardError> {
            if !self.state.lock().unwrap().status.enabled {
                return Err(ClipboardError::Disabled);
            }
            permit.apply_files(|| {
                self.files
                    .enabled()
                    .then_some(())
                    .ok_or(ClipboardError::FilesDisabled)
            })
        };

        let opened = bounded(
            session,
            &permit.cancel,
            Instant::now() + OPERATION_TIMEOUT,
            async {
                authorize()?;
                let file_cancel = self
                    .files
                    .clipboard_read_authority()
                    .ok_or(ClipboardError::FilesDisabled)?;
                let selection = self.file_selection(session, permit, entry)?;
                let file = selection.scanned().await?.file(index)?;
                let file = tokio::task::spawn_blocking(move || file.open_stream())
                    .await
                    .map_err(|_| ClipboardError::SourceUnavailable)??;
                authorize()?;
                Ok((file, file_cancel))
            },
        )
        .await;

        let (file, file_cancel) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                clipboard::warn_file_failure!(
                    "serve_fetch_file",
                    variant = "open",
                    clipboard_error = error.to_string().as_str(),
                    index = index
                );
                self.state.lock().unwrap().record_failure(error);
                let _ = tokio::time::timeout(OPERATION_TIMEOUT, async {
                    clipboard::send(stream, &Reply::from(error)).await?;
                    finish(stream)
                })
                .await;
                return Err(error);
            }
        };

        let permit_file_cancel = permit.file_cancel_token();
        let size = file.size();
        let mut sent = 0u64;
        let stream_result = async {
            authorize()?;
            tokio::time::timeout(
                FILE_CHUNK_TIMEOUT,
                clipboard::send(stream, &Reply::FileStream { size }),
            )
            .await
            .map_err(|_| ClipboardError::Transport)??;
            let mut buf = vec![0u8; CHUNK_BYTES];
            while sent < size {
                authorize()?;
                let want = (size - sent).min(buf.len() as u64) as usize;
                let source = file.clone();
                let (next_buffer, read) = tokio::time::timeout(
                    FILE_CHUNK_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        source
                            .read_at(sent, &mut buf[..want])
                            .map(|length| (buf, length))
                    }),
                )
                .await
                .map_err(|_| ClipboardError::Transport)?
                .map_err(|_| ClipboardError::SourceUnavailable)??;
                buf = next_buffer;
                if read == 0 {
                    return Err(ClipboardError::SourceUnavailable);
                }
                authorize()?;
                tokio::time::timeout(FILE_CHUNK_TIMEOUT, stream.write_chunk(&buf[..read]))
                    .await
                    .map_err(|_| ClipboardError::Transport)?
                    .map_err(|_| ClipboardError::Transport)?;
                sent += read as u64;
                self.state.lock().unwrap().status.body_bytes += read as u64;
            }
            tokio::time::timeout(
                FILE_CHUNK_TIMEOUT,
                tokio::task::spawn_blocking(move || file.validate_version()),
            )
            .await
            .map_err(|_| ClipboardError::Transport)?
            .map_err(|_| ClipboardError::SourceUnavailable)??;
            permit.apply_files(|| {
                if file_cancel.is_cancelled() || !self.files.enabled() {
                    return Err(ClipboardError::FilesDisabled);
                }
                finish(stream)
            })?;
            let receipt = async {
                let FileReceipt::Verified = clipboard::receive(stream).await?;
                clipboard::expect_end(stream).await
            };
            tokio::time::timeout(FILE_CHUNK_TIMEOUT, receipt)
                .await
                .map_err(|_| ClipboardError::Transport)??;
            authorize()
        };
        let stream_result = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => Err(ClipboardError::Stopped),
            _ = file_cancel.cancelled() => Err(ClipboardError::FilesDisabled),
            _ = permit_file_cancel.cancelled() => Err(permit.apply_files(|| Ok(())).err().unwrap_or(ClipboardError::FilesDenied)),
            result = tokio::time::timeout(PASTE_TIMEOUT, stream_result) => result.unwrap_or(Err(ClipboardError::Gone)),
        };

        match stream_result {
            Ok(_) => {
                let mut state = self.state.lock().unwrap();
                state.status.served += 1;
                Ok(())
            }
            Err(error) => {
                clipboard::warn_file_failure!(
                    "serve_fetch_file",
                    variant = "stream",
                    clipboard_error = error.to_string().as_str(),
                    index = index,
                    size = size,
                    total = sent
                );
                stream.cancel();
                self.state.lock().unwrap().record_failure(error);
                Err(error)
            }
        }
    }

    async fn source_body(
        &self,
        session: &Session,
        permit: &PeerPermit,
        entry: EntryRef,
        request: SourceRead,
    ) -> Result<Vec<u8>, ClipboardError> {
        permit.apply(|| Ok(()))?;
        let format = request.format;
        let body = session.host.read_if_current(request).await?;
        format.validate_body(&body)?;
        permit.apply(|| Ok(()))?;
        self.backing(session, entry, Some(format))?;
        Ok(body)
    }

    fn reserve_remote(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        version: EntryVersion,
        observed: Option<(HostRevision, u64)>,
    ) -> Result<(Arc<DelayedEntry>, HostRevision, Instant), ClipboardError> {
        let mut state = self.state.lock().unwrap();
        permit.apply_source(false, || Ok(()))?;
        let expected = session.host.observed().revision;
        if observed.is_some_and(|before| before != (expected, state.status.received)) {
            return Err(ClipboardError::Gone);
        }
        if state.latest.get(&permit.peer).is_some_and(|last| {
            last.instance == version.instance && last.generation >= version.generation
        }) {
            return Err(ClipboardError::Gone);
        }
        let started = Instant::now();
        let key = EntryRef {
            source: permit.peer,
            version,
        };
        let delayed = Arc::new(DelayedEntry::new(key, started + ENTRY_TTL, permit.clone()));
        if let Some((earlier, _)) = state.pending.replace((delayed.clone(), expected)) {
            earlier.retire();
        }
        state.latest.insert(permit.peer, version);
        state.status.received += 1;
        Ok((delayed, expected, started))
    }

    /// A newly admitted connection can carry a Current query even if the
    /// receiving desktop missed Changed while asleep.
    pub(crate) async fn member_connected(&self, peer: iroh::EndpointId) {
        let Some(session) = self.session() else {
            return;
        };
        let Ok(peer) = VerifyingKey::from_bytes(peer.as_bytes()) else {
            return;
        };
        if let Ok(permit) = self.authority(&session, peer).await {
            self.refresh_current(&session, permit).await;
        }
    }

    async fn refresh_current(&self, session: &Session, permit: Arc<PeerPermit>) {
        let requested = {
            let state = self.state.lock().unwrap();
            (session.host.observed().revision, state.status.received)
        };
        let Some(mut previous_reservation) = permit.refresh.acquire().await else {
            return;
        };
        let observed = {
            let state = self.state.lock().unwrap();
            let host = session.host.observed();
            let current = (host.revision, state.status.received);
            let same_peer_owns_clipboard = host.owned
                && state
                    .installed
                    .as_ref()
                    .is_some_and(|entry| entry.key.source == permit.peer);
            if !can_refresh_after_wait(
                requested,
                current,
                *previous_reservation,
                same_peer_owns_clipboard,
            ) {
                return;
            }
            current
        };
        let started = Instant::now();
        let Ok(Some(offer)) = bounded(
            session,
            &permit.cancel,
            started + OPERATION_TIMEOUT,
            query_current(session, &permit),
        )
        .await
        else {
            return;
        };
        if let Ok((entry, expected, _)) =
            self.reserve_remote(session, &permit, offer.entry, Some(observed))
        {
            // reserve_remote validated this sequence and incremented it under the state lock.
            *previous_reservation = Some(observed.1 + 1);
            self.install_offer(session, entry, expected, started, Ok(Some(offer)))
                .await;
        }
    }

    async fn get_current(
        &self,
        session: &Session,
        permit: &PeerPermit,
        delayed: Arc<DelayedEntry>,
        expected: HostRevision,
        started: Instant,
    ) {
        let offer = bounded(
            session,
            &delayed.cancel,
            started + OPERATION_TIMEOUT,
            query_current(session, permit),
        )
        .await;
        self.install_offer(session, delayed, expected, started, offer)
            .await;
    }

    async fn install_offer(
        &self,
        session: &Session,
        delayed: Arc<DelayedEntry>,
        expected: HostRevision,
        started: Instant,
        offer: Result<Option<Offer>, ClipboardError>,
    ) {
        let result = bounded(
            session,
            &delayed.cancel,
            started + OPERATION_TIMEOUT,
            async {
                let offer = offer?.ok_or(ClipboardError::Gone)?;
                if offer.entry != delayed.key.version {
                    return Err(ClipboardError::Gone);
                }
                let mut formats = session.host.formats();
                formats.retain(|format| offer.formats.contains(format));
                if formats.is_empty() {
                    return Err(ClipboardError::Unsupported);
                }
                if offer.remaining_ms == 0 || u128::from(offer.remaining_ms) > ENTRY_TTL.as_millis()
                {
                    return Err(ClipboardError::Protocol);
                }
                delayed.shorten_deadline(started + Duration::from_millis(offer.remaining_ms));
                session
                    .host
                    .install_delayed(delayed.clone(), expected, formats.clone())
                    .await
                    .map(|()| formats)
            },
        )
        .await;
        let mut state = self.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|(entry, _)| Arc::ptr_eq(entry, &delayed))
        {
            state.pending.take();
            if let Ok(installed_formats) = result {
                state.local.retire();
                state.current_files = None;
                state.source_cancel.cancel();
                state.status.installed += 1;
                state.status.current_formats = installed_formats;
                if let Some(previous) = state.installed.replace(delayed) {
                    previous.detach();
                }
                return;
            }
            // A transport error before installation can be retried after a
            // reconnect. A newer local copy or a newer announcement wins.
            if result == Err(ClipboardError::Transport)
                && session.host.observed().revision == expected
                && state.latest.get(&delayed.key.source) == Some(&delayed.key.version)
            {
                state.latest.remove(&delayed.key.source);
            }
        }
        delayed.retire();
        if let Err(error) = result {
            state.record_failure(error);
        }
    }

    async fn render(&self, session: &Session, request: RenderRequest) {
        match request {
            RenderRequest::Format {
                entry,
                format,
                retained,
                deadline,
                mut reply,
            } => {
                let cancel = if retained {
                    entry.permit_cancel()
                } else {
                    entry.cancel.clone()
                };
                let check = |value: Result<Vec<u8>, ClipboardError>| {
                    if retained {
                        entry.apply_retained(|| value)
                    } else {
                        entry.apply(|| value)
                    }
                };
                let result = {
                    let fetch = async {
                        let permit = self.authority(session, entry.key.source).await?;
                        let (connection, mut stream, version) = outgoing(session, &permit).await?;
                        if !version.supports(format) {
                            return Err(ClipboardError::Unsupported);
                        }
                        check(Ok(Vec::new()))?;
                        send_request(
                            &mut stream,
                            &Request::Fetch {
                                entry: entry.key.version,
                                format,
                            },
                        )
                        .await?;
                        let body = clipboard::read_body(&mut stream, format).await;
                        connection.end(b"clipboard data read");
                        check(body)
                    };
                    tokio::select! {
                        _ = reply.closed() => return,
                        result = bounded(session, &cancel, deadline, fetch) => result,
                    }
                };
                match &result {
                    Ok(bytes) => {
                        if format != Format::FileSelection {
                            let mut state = self.state.lock().unwrap();
                            state.status.body_bytes += bytes.len() as u64;
                        }
                    }
                    Err(error) => {
                        let mut state = self.state.lock().unwrap();
                        if *error == ClipboardError::Denied
                            && state
                                .installed
                                .as_ref()
                                .is_some_and(|installed| installed.key.source == entry.key.source)
                        {
                            if let Some(installed) = state.installed.take() {
                                installed.retire();
                            }
                            state.status.current_formats.clear();
                            session.host.clear_retired();
                        }
                        if format == Format::FileSelection {
                            state.record_failure(*error);
                        }
                    }
                }
                let _ = reply.send(result);
            }
            RenderRequest::CheckSelection { entry, reply } => {
                let result = bounded(
                    session,
                    &entry.permit_cancel(),
                    Instant::now() + OPERATION_TIMEOUT,
                    async {
                        entry.apply_retained(|| Ok(()))?;
                        let permit = self.authority(session, entry.key.source).await?;
                        let (connection, mut stream, version) = outgoing(session, &permit).await?;
                        if version != WireVersion::Files {
                            return Err(ClipboardError::Unsupported);
                        }
                        send_request(
                            &mut stream,
                            &Request::CheckSelection {
                                entry: entry.key.version,
                            },
                        )
                        .await?;
                        let response = clipboard::receive(&mut stream).await;
                        let result = match response? {
                            Reply::SelectionVisible => clipboard::expect_end(&mut stream).await,
                            Reply::Unavailable { reason } => Err(reason),
                            _ => Err(ClipboardError::Protocol),
                        };
                        connection.end(b"clipboard selection checked");
                        entry.apply_retained(|| result)
                    },
                )
                .await;
                if let Err(error) = result {
                    self.state.lock().unwrap().record_failure(error);
                }
                let _ = reply.send(result);
            }
            RenderRequest::BeginPaste {
                entry,
                lease,
                reply,
            } => {
                self.begin_paste(session, entry, lease, reply).await;
            }
            RenderRequest::FileStream {
                access,
                index,
                expected_size,
                chunks,
                cancel,
                verified,
            } => {
                self.stream_file(
                    session,
                    access,
                    index,
                    expected_size,
                    chunks,
                    cancel,
                    verified,
                )
                .await;
            }
        }
    }

    async fn begin_paste(
        &self,
        session: &Session,
        entry: Arc<DelayedEntry>,
        lease: PasteLease,
        reply: tokio::sync::oneshot::Sender<Result<(), ClipboardError>>,
    ) {
        let abort_on_exit = lease.aborted.clone().drop_guard();
        let revoke = entry.permit_cancel();
        let retired = entry.retired();
        let opening = bounded(
            session,
            &entry.cancel,
            entry.deadline().min(Instant::now() + OPERATION_TIMEOUT),
            async {
                let permit = self.authority(session, entry.key.source).await?;
                let (connection, mut stream, version) = outgoing(session, &permit).await?;
                if version != WireVersion::Files {
                    return Err(ClipboardError::Unsupported);
                }
                clipboard::send(
                    &mut stream,
                    &Request::BeginPaste {
                        entry: entry.key.version,
                    },
                )
                .await?;
                match clipboard::receive(&mut stream).await? {
                    Reply::PastePinned => Ok((connection, stream)),
                    Reply::Unavailable { reason } => Err(reason),
                    _ => Err(ClipboardError::Protocol),
                }
            },
        );
        let outcome = tokio::select! {
            biased;
            _ = lease.ended.cancelled() => return,
            result = opening => result,
        };
        let (connection, mut stream) = match outcome {
            Ok(value) => value,
            Err(error) => {
                clipboard::warn_file_failure!(
                    "begin_paste",
                    clipboard_error = error.to_string().as_str()
                );
                self.state.lock().unwrap().record_failure(error);
                let _ = reply.send(Err(error));
                return;
            }
        };
        entry.set_paste(lease.clone());
        let ended = if reply.send(Ok(())).is_ok() {
            tokio::select! {
                biased;
                _ = session.cancel.cancelled() => false,
                _ = revoke.cancelled() => false,
                _ = retired.cancelled() => false,
                _ = lease.ended.cancelled() => {
                    // Drain the acknowledgement so a direct connection cannot
                    // reset the FIN before the source releases its selection.
                    if finish(&mut stream).is_ok() {
                        let _ = tokio::time::timeout(OPERATION_TIMEOUT, clipboard::expect_end(&mut stream)).await;
                    }
                    true
                }
                _ = tokio::time::sleep(PASTE_TIMEOUT) => false,
                _ = expect_paste_end(&mut stream) => false,
            }
        } else {
            false
        };
        if ended {
            abort_on_exit.disarm();
        }
        stream.cancel();
        connection.end(b"clipboard paste ended");
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_file(
        &self,
        session: &Session,
        access: Arc<FileAccess>,
        index: u32,
        expected_size: u64,
        chunks: mpsc::Sender<FileChunk>,
        cancel: CancellationToken,
        verified: tokio::sync::oneshot::Receiver<()>,
    ) {
        let mut received = 0u64;
        let mut stage = "open";
        let outcome = async {
            let (connection, mut stream, size) = tokio::time::timeout(OPERATION_TIMEOUT, async {
                access.check()?;
                let permit = self.authority(session, access.entry.key.source).await?;
                let (connection, mut stream, version) = outgoing(session, &permit).await?;
                if version != WireVersion::Files {
                    return Err(ClipboardError::Unsupported);
                }
                clipboard::send(
                    &mut stream,
                    &Request::FetchFile {
                        entry: access.entry.key.version,
                        index,
                    },
                )
                .await?;
                let size = match clipboard::receive(&mut stream).await? {
                    Reply::FileStream { size } => size,
                    Reply::Unavailable { reason } => return Err(reason),
                    _ => return Err(ClipboardError::Protocol),
                };
                if size != expected_size {
                    return Err(ClipboardError::Protocol);
                }
                Ok((connection, stream, size))
            })
            .await
            .map_err(|_| ClipboardError::Transport)??;
            stage = "body";
            while received < size {
                access.check()?;
                let chunk = tokio::time::timeout(FILE_CHUNK_TIMEOUT, stream.read_chunk())
                    .await
                    .map_err(|_| ClipboardError::Transport)?
                    .map_err(|_| ClipboardError::Transport)?;
                if chunk.is_empty() || chunk.len() as u64 > size - received {
                    return Err(ClipboardError::Protocol);
                }
                received += chunk.len() as u64;
                self.state.lock().unwrap().status.body_bytes += chunk.len() as u64;
                access.check()?;
                tokio::time::timeout(FILE_CHUNK_TIMEOUT, chunks.send(FileChunk::Data(chunk)))
                    .await
                    .map_err(|_| ClipboardError::Transport)?
                    .map_err(|_| ClipboardError::Stopped)?;
            }
            stage = "end";
            tokio::time::timeout(FILE_CHUNK_TIMEOUT, clipboard::expect_end(&mut stream))
                .await
                .map_err(|_| ClipboardError::Transport)??;
            access.check()?;
            tokio::time::timeout(FILE_CHUNK_TIMEOUT, chunks.send(FileChunk::Eof))
                .await
                .map_err(|_| ClipboardError::Transport)?
                .map_err(|_| ClipboardError::Stopped)?;
            stage = "verify";
            // A clean server FIN alone is not a successful application read.
            tokio::time::timeout(FILE_CHUNK_TIMEOUT, verified)
                .await
                .map_err(|_| ClipboardError::Transport)?
                .map_err(|_| access.check().err().unwrap_or(ClipboardError::Stopped))?;
            access.check()?;
            tokio::time::timeout(FILE_CHUNK_TIMEOUT, async {
                clipboard::send(&mut stream, &FileReceipt::Verified).await?;
                finish(&mut stream)?;
                if !connection.is_member() {
                    stream
                        .wait_until_sent()
                        .await
                        .map_err(|_| ClipboardError::Transport)?;
                }
                Ok(())
            })
            .await
            .map_err(|_| ClipboardError::Transport)??;
            connection.end(b"clipboard file read");
            Ok(())
        };

        let result = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => Err(ClipboardError::Stopped),
            _ = cancel.cancelled() => return,
            error = access.interrupted() => Err(error),
            result = tokio::time::timeout_at(access.deadline.into(), outcome) => result.unwrap_or(Err(ClipboardError::Gone)),
        };
        match result {
            Ok(()) => self.state.lock().unwrap().status.rendered += 1,
            Err(error) => {
                clipboard::warn_file_failure!(
                    "stream_file",
                    variant = stage,
                    clipboard_error = error.to_string().as_str(),
                    index = index,
                    size = expected_size,
                    total = received
                );
                // Fence already queued or spooled bytes before dropping the producer.
                access.fail(error);
                self.state.lock().unwrap().record_failure(error);
            }
        }
    }
}

fn can_refresh_after_wait(
    requested: (HostRevision, u64),
    current: (HostRevision, u64),
    previous_reservation: Option<u64>,
    same_peer_owns_clipboard: bool,
) -> bool {
    if requested == current {
        return true;
    }
    // The preceding query may reserve and install V1 while V2 waits. Only that
    // query's own changes can advance the baseline for V2.
    let (requested_revision, requested_count) = requested;
    let (current_revision, current_count) = current;
    previous_reservation == Some(current_count)
        && (requested_count == current_count
            || requested_count.checked_add(1) == Some(current_count))
        && (requested_revision == current_revision || same_peer_owns_clipboard)
}

async fn query_current(
    session: &Session,
    permit: &PeerPermit,
) -> Result<Option<Offer>, ClipboardError> {
    let (connection, mut stream, version) = outgoing(session, permit).await?;
    send_request(&mut stream, &Request::Current).await?;
    let reply = clipboard::receive(&mut stream).await?;
    clipboard::expect_end(&mut stream).await?;
    connection.end(b"clipboard current read");
    match reply {
        Reply::Current { mut offer } => {
            if let Some(offer) = &mut offer {
                offer.formats.retain(|format| version.supports(*format));
            }
            Ok(offer.filter(|offer| !offer.formats.is_empty()))
        }
        Reply::Unavailable { reason } => Err(reason),
        _ => Err(ClipboardError::Protocol),
    }
}

async fn bounded<T>(
    session: &Session,
    cancel: &CancellationToken,
    deadline: Instant,
    work: impl Future<Output = Result<T, ClipboardError>>,
) -> Result<T, ClipboardError> {
    tokio::select! {
        biased;
        _ = session.cancel.cancelled() => Err(ClipboardError::Stopped),
        _ = cancel.cancelled() => Err(ClipboardError::Denied),
        result = tokio::time::timeout_at(deadline.into(), work) => result.unwrap_or(Err(ClipboardError::Transport)),
    }
}

async fn outgoing(
    session: &Session,
    permit: &PeerPermit,
) -> Result<(ServiceTransport, DataStream, WireVersion), ClipboardError> {
    permit.apply(|| Ok(()))?;
    let peer =
        iroh::EndpointId::from_bytes(permit.peer.as_bytes()).map_err(|_| ClipboardError::Denied)?;
    let connection = session
        .resources
        .connect_service(EndpointAddr::new(peer), MemberService::Clipboard)
        .await
        .map_err(|_| ClipboardError::Transport)?;
    if connection.remote_id() != peer {
        return Err(ClipboardError::Denied);
    }
    let mut stream = connection
        .stream(true)
        .await
        .map_err(|_| ClipboardError::Transport)?;
    let transport = connection.clipboard_transport_version();
    match clipboard::open(&mut stream, transport).await {
        Ok(version) => {
            let version = version.limited_by(transport);
            Ok((connection, stream, version))
        }
        Err(error) => {
            connection.end(b"clipboard unavailable");
            Err(error)
        }
    }
}

fn finish(stream: &mut DataStream) -> Result<(), ClipboardError> {
    stream.finish().map_err(|_| ClipboardError::Transport)
}

#[cfg(all(not(target_os = "windows"), test))]
mod tests {
    use super::*;
    use crate::{
        clipboard::{ClipboardStatus, FileSelectionManifest, Format, HtmlFragment},
        manual_admission::AdmissionStage,
        resources::{Resource, ResourceConfig, ResourceTable, ResourceUse},
        service_policy::{self, Service},
        system_clipboard::{TestClipboardController, with_test_host},
    };
    use std::net::Ipv4Addr;

    struct PairedClipboard {
        _root: tempfile::TempDir,
        _relay: iroh_relay::server::Server,
        source: NativeClient,
        target: NativeClient,
        source_host: TestClipboardController,
        target_host: TestClipboardController,
    }

    static TEST_HOST_ENABLE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn enable_with_test_host(client: &NativeClient) -> TestClipboardController {
        let _guard = TEST_HOST_ENABLE_LOCK.lock().await;
        let rx = with_test_host();
        client.enable_clipboard().await.unwrap();
        rx.await.unwrap()
    }

    async fn start_pair() -> PairedClipboard {
        let mut relay_config = iroh_relay::server::ServerConfig::default();
        relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
            Ipv4Addr::LOCALHOST,
            0,
        )));
        let relay = iroh_relay::server::Server::spawn(relay_config)
            .await
            .unwrap();
        let mut resources = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![Resource {
                url: format!("http://{}/", relay.http_addr().unwrap()),
                uses: [ResourceUse::DataRelay].into(),
                limitation: "local clipboard test".into(),
            }],
        });
        resources.udp_direct_disabled = true;
        resources.tcp_direct_disabled = true;

        let root = tempfile::tempdir().unwrap();
        let source = NativeClient::create_with_resources(
            root.path().join("source"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        source
            .export_recovery_card_to(root.path().join("card"), None)
            .await
            .unwrap();
        source.acknowledge_recovery_saved().await.unwrap();
        let invite = source
            .issue_precode(service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let target = NativeClient::join_with_resources(
            root.path().join("target"),
            &invite,
            Ipv4Addr::LOCALHOST,
            resources,
        )
        .await
        .unwrap();
        assert_eq!(
            target.request_admission(&invite).await.unwrap(),
            AdmissionStage::Complete
        );

        let source_host = enable_with_test_host(&source).await;
        let target_host = enable_with_test_host(&target).await;

        // Wait until both nodes know each other's clipboard declaration.
        wait_until(Duration::from_secs(10), || async {
            let s = source.service_status().await.ok();
            let t = target.service_status().await.ok();
            s.is_some() && t.is_some()
        })
        .await;

        PairedClipboard {
            _root: root,
            _relay: relay,
            source,
            target,
            source_host,
            target_host,
        }
    }

    async fn read_status(client: &NativeClient) -> ClipboardStatus {
        serde_json::from_value(client.clipboard_status().await.unwrap()).unwrap()
    }

    async fn wait_until<F, Fut>(limit: Duration, mut pred: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let start = Instant::now();
        while start.elapsed() < limit {
            if pred().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("timed out waiting for clipboard test condition after {limit:?}");
    }

    async fn deny_service_for_target(
        source: &NativeClient,
        target: &NativeClient,
        service: Service,
    ) {
        let service_name = match service {
            Service::Files => "files",
            Service::Clipboard => "clipboard",
            _ => unreachable!(),
        };
        let status = source.service_status().await.unwrap();
        let entry = status["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["service"] == service_name)
            .unwrap();
        let mut policy: service_policy::RuleStatus =
            serde_json::from_value(entry["policy"].clone()).unwrap();
        let target_key = VerifyingKey::from_bytes(target.address().id.as_bytes()).unwrap();
        policy.rule.denied.insert(target_key);
        source
            .set_service_rule(policy.provider, service, policy.revision, policy.rule)
            .await
            .unwrap();
    }

    async fn assert_fresh_copy_not_installed(
        pair: &PairedClipboard,
        previous: &DelayedEntry,
        format: Format,
        copy: impl FnOnce(),
    ) {
        let before = read_status(&pair.target).await;
        copy();
        let source = &pair.source.runtime().clipboard;
        wait_until(Duration::from_secs(5), || async {
            source
                .state
                .lock()
                .unwrap()
                .local
                .offer(Instant::now())
                .is_some_and(|offer| {
                    offer.entry != previous.key.version && offer.formats == [format]
                })
        })
        .await;
        let fresh = source
            .state
            .lock()
            .unwrap()
            .local
            .offer(Instant::now())
            .unwrap();

        let target = &pair.target.runtime().clipboard;
        // Check a fresh Current query and the receiver's Changed admission gate.
        target.member_connected(pair.source.address().id).await;
        let session = target.session().unwrap();
        let permit = target
            .authority(&session, previous.key.source)
            .await
            .unwrap();
        assert!(matches!(
            target.reserve_remote(&session, &permit, fresh.entry, None),
            Err(ClipboardError::Denied)
        ));
        let after = read_status(&pair.target).await;
        assert_eq!(after.installed, before.installed);
        assert_eq!(after.received, before.received);
        assert!(pair.target_host.installed_entry().is_none());
    }

    async fn read_file_stream(
        host: &TestClipboardController,
        entry: Arc<DelayedEntry>,
        index: u32,
        expected_size: u64,
    ) -> Result<Vec<u8>, ClipboardError> {
        let (mut rx, ack, cancel, access) =
            host.open_file_stream(entry, index, expected_size).await?;
        let mut out = Vec::new();
        loop {
            let chunk = rx.recv().await;
            access.check()?;
            match chunk {
                Some(FileChunk::Data(chunk)) => out.extend_from_slice(&chunk),
                Some(FileChunk::Eof) => {
                    assert_eq!(out.len() as u64, expected_size);
                    assert!(ack.send(()).is_ok());
                    // Let the verified receipt reach the source before closing the adapter.
                    cancel.disarm();
                    return Ok(out);
                }
                None => return Err(ClipboardError::Stopped),
            }
        }
    }

    #[tokio::test]
    async fn multi_format_on_demand_relay_transfers_zero_bytes_before_paste_and_updates_diagnostics()
     {
        let pair = start_pair().await;

        let html = HtmlFragment {
            context: "<html><body><b>hello</b></body></html>",
            start: 12,
            end: 24,
        }
        .to_wire();
        let plain = b"hello".to_vec();

        pair.source_host.set_local(vec![
            (Format::HtmlFragment, html.clone()),
            (Format::PlainUtf8, plain.clone()),
        ]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;

        let src_before = read_status(&pair.source).await;
        let dst_before = read_status(&pair.target).await;
        assert_eq!(src_before.served, 0);
        assert_eq!(src_before.body_bytes, 0);
        assert_eq!(dst_before.rendered, 0);
        assert_eq!(dst_before.body_bytes, 0);
        assert_eq!(dst_before.failed, 0);
        assert!(dst_before.current_formats.contains(&Format::HtmlFragment));
        assert!(dst_before.current_formats.contains(&Format::PlainUtf8));

        let (installed, formats) = pair.target_host.installed_entry().unwrap();
        assert!(formats.contains(&Format::HtmlFragment));
        let rendered_html = pair
            .target_host
            .render_format(installed, Format::HtmlFragment, false)
            .await
            .unwrap();
        assert_eq!(rendered_html, html);

        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.source).await.served == 1
                && read_status(&pair.target).await.rendered == 1
        })
        .await;
        assert_eq!(
            read_status(&pair.source).await.body_bytes,
            html.len() as u64
        );
        assert_eq!(
            read_status(&pair.target).await.body_bytes,
            html.len() as u64
        );

        // Minimal valid 1x1 transparent PNG (IHDR + IDAT + IEND with valid CRCs).
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        pair.source_host
            .set_local(vec![(Format::ImagePng, png.clone())]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 2
        })
        .await;
        assert_eq!(
            read_status(&pair.source).await.body_bytes,
            html.len() as u64,
            "PNG offer/install must not transfer body bytes before paste"
        );
        assert_eq!(
            read_status(&pair.target).await.current_formats,
            vec![Format::ImagePng]
        );

        let (installed_png, _) = pair.target_host.installed_entry().unwrap();
        let rendered_png = pair
            .target_host
            .render_format(installed_png, Format::ImagePng, false)
            .await
            .unwrap();
        assert_eq!(rendered_png, png);

        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.source).await.served == 2
                && read_status(&pair.target).await.rendered == 2
        })
        .await;
        assert_eq!(
            read_status(&pair.source).await.body_bytes,
            (html.len() + png.len()) as u64
        );
        assert_eq!(
            read_status(&pair.target).await.body_bytes,
            (html.len() + png.len()) as u64
        );
        assert_eq!(read_status(&pair.source).await.failed, 0);
        assert_eq!(read_status(&pair.target).await.failed, 0);

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_files_revocation_interrupts_queued_bytes_without_granting_new_reads() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        pair.source
            .enable_files(inbox.path().to_owned())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        let selection = tempfile::tempdir().unwrap();
        let large = selection.path().join("large.bin");
        let size = 8 * 1024 * 1024;
        std::fs::File::create(&large)
            .unwrap()
            .set_len(size)
            .unwrap();
        pair.source_host.set_local_files(vec![large]);
        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed > 0
        })
        .await;
        let (entry, _) = pair.target_host.installed_entry().unwrap();
        let manifest = pair
            .target_host
            .render_format(entry.clone(), Format::FileSelection, true)
            .await
            .unwrap();
        let descriptors = FileSelectionManifest::from_wire(&manifest).unwrap();
        assert_eq!(descriptors.entries[0].size, size);
        assert_eq!(read_status(&pair.source).await.body_bytes, 0);
        let (mut chunks, _verified, _cancel, access) = pair
            .target_host
            .open_file_stream(entry.clone(), 0, size)
            .await
            .unwrap();
        assert!(matches!(chunks.recv().await, Some(FileChunk::Data(_))));

        deny_service_for_target(&pair.source, &pair.target, Service::Files).await;
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        assert_eq!(access.check(), Err(ClipboardError::FilesDenied));
        assert!(
            entry.apply_retained(|| Ok(())).is_ok(),
            "Files rules do not hide descriptors"
        );
        pair.target_host
            .check_selection(entry.clone())
            .await
            .unwrap();
        while let Some(chunk) = tokio::time::timeout(OPERATION_TIMEOUT, chunks.recv())
            .await
            .unwrap()
        {
            match chunk {
                FileChunk::Data(_) => {
                    assert!(access.check().is_err(), "cached bytes must be fenced")
                }
                FileChunk::Eof => panic!("a revoked transfer cannot finish"),
            }
        }
        assert_eq!(read_status(&pair.target).await.rendered, 0);
        assert_eq!(read_status(&pair.source).await.served, 0);

        assert!(entry.apply_retained(|| Ok(())).is_ok());
        deny_service_for_target(&pair.source, &pair.target, Service::Clipboard).await;
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        assert_eq!(entry.apply_retained(|| Ok(())), Err(ClipboardError::Denied));
        assert!(matches!(
            entry.start_file(None),
            Err(ClipboardError::Denied)
        ));
        assert!(pair.target_host.installed_entry().is_none());
        assert!(read_status(&pair.target).await.current_formats.is_empty());
        let fresh = selection.path().join("fresh.bin");
        std::fs::write(&fresh, b"fresh file").unwrap();
        assert_fresh_copy_not_installed(&pair, &entry, Format::FileSelection, || {
            pair.source_host.set_local_files(vec![fresh]);
        })
        .await;
        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_synced_disables_fence_completed_reads_and_clear_materialized_entries() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        pair.source
            .enable_files(inbox.path().to_owned())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        let selection = tempfile::tempdir().unwrap();
        let path = selection.path().join("cached.txt");
        std::fs::write(&path, b"cached").unwrap();
        pair.source_host.set_local_files(vec![path]);
        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed == 1
        })
        .await;
        let (file_entry, _) = pair.target_host.installed_entry().unwrap();
        let (mut chunks, ack, cancel, access) = pair
            .target_host
            .open_file_stream(file_entry.clone(), 0, 6)
            .await
            .unwrap();
        let cached = match chunks.recv().await.unwrap() {
            FileChunk::Data(bytes) => bytes,
            FileChunk::Eof => panic!("missing file body"),
        };
        assert_eq!(cached, b"cached");
        assert!(matches!(chunks.recv().await, Some(FileChunk::Eof)));
        ack.send(()).unwrap();
        cancel.disarm();
        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.target).await.rendered == 1
        })
        .await;
        assert!(access.apply(|| &cached).is_ok());

        pair.source.disable_files().await.unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        assert_eq!(access.apply(|| &cached), Err(ClipboardError::FilesDisabled));
        assert!(
            pair.target_host.installed_entry().is_some(),
            "Files disable leaves descriptors installed"
        );
        assert!(file_entry.apply_retained(|| Ok(())).is_ok());

        pair.source_host
            .set_local(vec![(Format::PlainUtf8, b"rendered".to_vec())]);
        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed == 2
        })
        .await;
        let (text_entry, _) = pair.target_host.installed_entry().unwrap();
        assert_eq!(
            pair.target_host
                .render_format(text_entry.clone(), Format::PlainUtf8, false)
                .await
                .unwrap(),
            b"rendered"
        );
        pair.source.disable_clipboard().await.unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        assert_eq!(text_entry.apply(|| Ok(())), Err(ClipboardError::Denied));
        assert!(pair.target_host.installed_entry().is_none());
        assert!(read_status(&pair.target).await.current_formats.is_empty());
        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn file_selection_manifest_streams_on_demand_and_enforces_dual_authority_and_revoke() {
        let pair = start_pair().await;

        let payload_dir = tempfile::tempdir().unwrap();
        let doc_bytes: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
        let sub_bytes: Vec<u8> = (0..(64 * 1024)).map(|i| ((i * 7) % 239) as u8).collect();
        let doc_path = payload_dir.path().join("doc.txt");
        let folder_path = payload_dir.path().join("folder");
        std::fs::write(&doc_path, &doc_bytes).unwrap();
        std::fs::create_dir_all(folder_path.join("empty_dir")).unwrap();
        std::fs::write(folder_path.join("sub.bin"), &sub_bytes).unwrap();

        pair.source_host
            .set_local_files(vec![doc_path.clone(), folder_path.clone()]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;

        let (file_entry, installed_formats) = pair.target_host.installed_entry().unwrap();
        assert_eq!(installed_formats, vec![Format::FileSelection]);
        assert_eq!(read_status(&pair.source).await.body_bytes, 0);
        assert_eq!(read_status(&pair.target).await.body_bytes, 0);

        // Manifest fetch succeeds under Clipboard authority alone (Files is still disabled)
        // and transfers zero file body bytes.
        let manifest_wire = pair
            .target_host
            .render_format(file_entry.clone(), Format::FileSelection, true)
            .await
            .unwrap();
        let manifest = FileSelectionManifest::from_wire(&manifest_wire).unwrap();
        let doc_idx = manifest
            .entries
            .iter()
            .position(|entry| entry.path == "doc.txt")
            .unwrap();
        let sub_idx = manifest
            .entries
            .iter()
            .position(|entry| entry.path == r"folder\sub.bin")
            .unwrap();
        assert!(
            manifest
                .entries
                .iter()
                .any(|entry| entry.path == r"folder\empty_dir" && entry.directory)
        );
        assert_eq!(read_status(&pair.source).await.body_bytes, 0);
        assert_eq!(read_status(&pair.target).await.body_bytes, 0);

        // Attempting to stream file bytes while Source has Files disabled fails immediately.
        let disabled_err = read_file_stream(
            &pair.target_host,
            file_entry.clone(),
            doc_idx as u32,
            doc_bytes.len() as u64,
        )
        .await
        .unwrap_err();
        assert_eq!(disabled_err, ClipboardError::FilesDisabled);
        assert!(read_status(&pair.target).await.failed >= 1);
        assert!(read_status(&pair.target).await.last_error.is_some());

        // Enable Files on Source -> streaming doc.txt succeeds byte-exact!
        let inbox = tempfile::tempdir().unwrap();
        pair.source
            .enable_files(inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        {
            let provider = &pair.source.runtime().clipboard;
            let all_file_slots = tokio::time::timeout(
                OPERATION_TIMEOUT,
                provider.file_streams.acquire_many(MAX_FILE_STREAMS as u32),
            )
            .await
            .unwrap()
            .unwrap();
            pair.target_host
                .check_selection(file_entry.clone())
                .await
                .unwrap();
            assert_eq!(
                read_file_stream(
                    &pair.target_host,
                    file_entry.clone(),
                    doc_idx as u32,
                    doc_bytes.len() as u64,
                )
                .await
                .unwrap_err(),
                ClipboardError::Busy
            );
            drop(all_file_slots);
        }
        let received_doc = read_file_stream(
            &pair.target_host,
            file_entry.clone(),
            doc_idx as u32,
            doc_bytes.len() as u64,
        )
        .await
        .unwrap();
        assert_eq!(received_doc, doc_bytes);
        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.source).await.served == 1
                && read_status(&pair.target).await.rendered == 1
        })
        .await;
        assert_eq!(
            read_status(&pair.source).await.body_bytes,
            doc_bytes.len() as u64
        );
        assert_eq!(
            read_status(&pair.target).await.body_bytes,
            doc_bytes.len() as u64
        );
        assert_eq!(
            read_status(&pair.target).await.last_error.as_deref(),
            Some(ClipboardError::Busy.diagnostic_summary()),
        );

        let failed_before = read_status(&pair.target).await.failed;
        let (mut chunks, receipt, cancel, rejected) = pair
            .target_host
            .open_file_stream(file_entry.clone(), doc_idx as u32, doc_bytes.len() as u64)
            .await
            .unwrap();
        while let FileChunk::Data(_) = chunks.recv().await.expect("verified file stream") {}
        // The destination rejected the final write after the adapter saw EOF.
        rejected.fail(ClipboardError::Write);
        drop(receipt);
        cancel.disarm();
        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.target).await.failed > failed_before
        })
        .await;
        let status = read_status(&pair.target).await;
        assert_eq!(status.failed, failed_before + 1);
        assert_eq!(
            status.last_error.as_deref(),
            Some(ClipboardError::Write.diagnostic_summary())
        );
        assert_eq!(status.rendered, 1);
        assert_eq!(read_status(&pair.source).await.served, 1);

        let individual_access = file_entry.start_file(None).unwrap();

        // A committed paste outlives more than two copies and its original TTL.
        let (lease, paste_guard) = pair
            .target_host
            .start_paste(file_entry.clone())
            .await
            .unwrap();
        for n in 2..=5 {
            if n < 5 {
                let newer = payload_dir.path().join(format!("newer-{n}.txt"));
                std::fs::write(&newer, n.to_string()).unwrap();
                pair.source_host.set_local_files(vec![newer]);
            } else {
                pair.source_host
                    .set_local(vec![(Format::PlainUtf8, b"newer-text".to_vec())]);
            }
            wait_until(Duration::from_secs(10), || async {
                read_status(&pair.target).await.installed >= n
            })
            .await;
        }
        file_entry.shorten_deadline(Instant::now());
        let superseded = PasteLease::new();
        superseded.aborted.cancel();
        file_entry.set_paste(superseded.clone());
        assert!(matches!(
            file_entry.start_file(Some(&superseded)),
            Err(ClipboardError::Gone)
        ));
        assert!(
            matches!(file_entry.start_file(None), Err(ClipboardError::Gone)),
            "an unread stream opened before StartOperation cannot use the later lease"
        );
        let received_sub = read_file_stream(
            &pair.target_host,
            file_entry.clone(),
            sub_idx as u32,
            sub_bytes.len() as u64,
        )
        .await
        .unwrap();
        assert_eq!(received_sub, sub_bytes);

        let paste_access = file_entry.start_file(Some(&lease)).unwrap();
        assert!(paste_access.check().is_ok());
        drop(paste_guard);
        assert!(matches!(
            file_entry.start_file(Some(&lease)),
            Err(ClipboardError::Gone)
        ));
        assert_eq!(paste_access.check(), Err(ClipboardError::Gone));
        wait_until(Duration::from_secs(5), || async {
            file_entry.apply_retained(|| Ok(())).is_err()
                && pair
                    .source
                    .runtime()
                    .clipboard
                    .state
                    .lock()
                    .unwrap()
                    .paste_pins
                    .iter()
                    .all(|pin| pin.strong_count() == 0)
        })
        .await;
        assert!(matches!(
            read_file_stream(
                &pair.target_host,
                file_entry.clone(),
                doc_idx as u32,
                doc_bytes.len() as u64
            )
            .await,
            Err(ClipboardError::Gone)
        ));

        // An individual read retains its own authorization, not the selection.
        assert!(individual_access.check().is_ok());
        {
            let relay = &pair.source.runtime().clipboard;
            let session = relay.session().unwrap();
            let peer = VerifyingKey::from_bytes(pair.target.address().id.as_bytes()).unwrap();
            let permit = relay.authority(&session, peer).await.unwrap();
            assert!(matches!(
                relay.file_selection(&session, &permit, file_entry.key.version),
                Err(ClipboardError::Gone)
            ));
        }

        // Revoke while the installed text is still fresh.
        let (plain_entry, _) = pair.target_host.installed_entry().unwrap();
        assert!(plain_entry.apply(|| Ok(())).is_ok());
        deny_service_for_target(&pair.source, &pair.target, Service::Clipboard).await;
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        assert!(pair.target_host.installed_entry().is_none());
        let denied = pair
            .target_host
            .render_format(plain_entry.clone(), Format::PlainUtf8, false)
            .await
            .unwrap_err();
        assert_eq!(denied, ClipboardError::Denied);
        assert!(read_status(&pair.target).await.current_formats.is_empty());
        assert_fresh_copy_not_installed(&pair, &plain_entry, Format::PlainUtf8, || {
            pair.source_host.set_local(vec![(
                Format::PlainUtf8,
                b"fresh after revocation".to_vec(),
            )]);
        })
        .await;
        wait_until(Duration::from_secs(5), || async {
            file_entry.apply_retained(|| Ok(())).is_err()
        })
        .await;

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }
}

async fn refuse_request(
    connection: &ServiceTransport,
    stream: &mut DataStream,
    deadline: tokio::time::Instant,
    error: ClipboardError,
) -> Result<(), ClipboardError> {
    tokio::time::timeout_at(deadline, async {
        clipboard::send(stream, &Reply::from(error)).await?;
        finish(stream)?;
        connection.drain_legacy_before(deadline).await;
        Err(error)
    })
    .await
    .unwrap_or(Err(ClipboardError::Transport))
}

async fn expect_paste_end(stream: &mut DataStream) -> Result<(), ClipboardError> {
    match stream.read_chunk_without_timeout().await {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(ClipboardError::Protocol),
        Err(_) => Err(ClipboardError::Transport),
    }
}

async fn send_request(stream: &mut DataStream, request: &Request) -> Result<(), ClipboardError> {
    clipboard::send(stream, request).await?;
    finish(stream)
}

impl NativeClient {
    pub async fn enable_clipboard(&self) -> Result<serde_json::Value, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let relay = &runtime.clipboard;
        let _setup = relay.setup.lock().await;
        if relay.status().enabled {
            return self.clipboard_status().await;
        }
        let (render, renders) = mpsc::channel(16);
        let weak = Arc::downgrade(relay);
        let wake = Arc::new(Notify::new());
        let (host, mut changes) = match RelayHost::start(
            render,
            wake.clone(),
            Arc::new(move |result| {
                if let Some(relay) = weak.upgrade() {
                    let mut state = relay.state.lock().unwrap();
                    match result {
                        Ok(()) => {
                            state.status.rendered += 1;
                        }
                        Err(error) => {
                            state.record_failure(error);
                        }
                    }
                }
            }),
        ) {
            Ok(started) => started,
            Err(error) => {
                relay.state.lock().unwrap().record_error_only(error);
                return Err(error.into());
            }
        };
        // The startup observation is just a baseline. Do not read or publish it.
        changes.borrow_and_update();
        {
            let _writer =
                crate::native_services::NativeServices::lock_policy_writer(&runtime.services).await;
            let node = runtime.node.lock().await;
            if let Err(error) = runtime
                .services
                .lock()
                .await
                .declare_clipboard(&node, &runtime.files, true, true)
                .await
            {
                host.close().await;
                return Err(error);
            }
        }
        let session = Arc::new(Session {
            host,
            node: runtime.node.clone(),
            services: runtime.services.clone(),
            resources: runtime.resources.clone(),
            wake,
            cancel: CancellationToken::new(),
        });
        {
            let mut state = relay.state.lock().unwrap();
            state.status.enabled = true;
            state.status.capability = system_clipboard::capability();
        }
        session.wake.notify_one();
        let task = tokio::spawn(relay.clone().monitor(session.clone(), changes, renders));
        *relay.running.lock().unwrap() = Some(Running { session, task });
        self.clipboard_status().await
    }

    pub async fn disable_clipboard(&self) -> Result<(), ClientError> {
        self.runtime().disable_clipboard().await
    }

    pub async fn clipboard_status(&self) -> Result<serde_json::Value, ClientError> {
        let mut status = self.runtime().clipboard.status();
        if !status.enabled {
            status.capability = system_clipboard::current_capability().await;
        }
        Ok(serde_json::to_value(status)?)
    }
}

impl NativeClientRuntime {
    pub(crate) async fn disable_clipboard(&self) -> Result<(), ClientError> {
        self.clipboard.stop_now();
        let _setup = self.clipboard.setup.lock().await;
        self.clipboard.close_locked().await;
        let _writer =
            crate::native_services::NativeServices::lock_policy_writer(&self.services).await;
        let node = self.node.lock().await;
        self.services
            .lock()
            .await
            .declare_clipboard(
                &node,
                &self.files,
                system_clipboard::capability().read,
                false,
            )
            .await
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::{HostRevision, can_refresh_after_wait};

    #[test]
    fn queued_refresh_accepts_its_predecessor_but_preserves_competing_changes() {
        let scheduled = (HostRevision(7), 3);
        let installed = (HostRevision(8), 4);
        assert!(can_refresh_after_wait(scheduled, installed, Some(4), true));
        assert!(can_refresh_after_wait(
            (HostRevision(7), 4),
            installed,
            Some(4),
            true
        ));
        // The user copied locally, or another announcement was accepted.
        assert!(!can_refresh_after_wait(
            scheduled,
            (HostRevision(9), 4),
            Some(4),
            false
        ));
        assert!(!can_refresh_after_wait(
            scheduled,
            (HostRevision(8), 5),
            Some(4),
            true
        ));
        assert!(!can_refresh_after_wait(scheduled, installed, Some(3), true));
    }
}

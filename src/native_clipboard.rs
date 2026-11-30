//! Current-entry clipboard relay on node-owned member streams.
use crate::{
    clipboard::{
        self, ClipboardError, ClipboardStatus, ENTRY_TTL, EntryRef, EntryVersion, Format,
        HostRevision, LocalCurrent, OPERATION_TIMEOUT, Offer, Reply, Request,
    },
    data_stream::DataStream,
    native_client::{ClientError, NativeClient, NativeClientRuntime},
    native_member_services::{MemberService, ServiceTransport},
    native_network::NativeNetwork,
    native_services::NativeServices,
    resources::ResourceEndpoint,
    service_policy::{Service, ServiceAccess},
    system_clipboard::{
        self, DelayedEntry, PeerPermit, RelayHost, RenderRequest, Snapshot, SourceRead,
    },
};
use futures_util::{StreamExt, stream};
use iroh::EndpointAddr;
use p2panda_core::VerifyingKey;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify, Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

struct RelayState {
    status: ClipboardStatus,
    local: LocalCurrent,
    source_cancel: CancellationToken,
    permits: BTreeMap<VerifyingKey, Arc<PeerPermit>>,
    latest: BTreeMap<VerifyingKey, EntryVersion>,
    pending: Option<(Arc<DelayedEntry>, HostRevision)>,
    installed: Option<Arc<DelayedEntry>>,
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
    gate: crate::admission_gate::AdmissionGate,
}

pub(crate) struct ClipboardOwner(pub Arc<NativeClipboard>);
impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        self.0.stop_now();
    }
}

impl NativeClipboard {
    pub fn new(gate: crate::admission_gate::AdmissionGate, local: VerifyingKey) -> Arc<Self> {
        Arc::new(Self {
            state: SyncMutex::new(RelayState {
                status: ClipboardStatus::new(system_clipboard::capability()),
                local: LocalCurrent::new(local, rand::random()),
                source_cancel: CancellationToken::new(),
                permits: BTreeMap::new(),
                latest: BTreeMap::new(),
                pending: None,
                installed: None,
            }),
            running: SyncMutex::new(None),
            setup: Mutex::new(()),
            receiving: Semaphore::new(8),
            gate,
        })
    }

    pub fn status(&self) -> ClipboardStatus {
        self.state.lock().unwrap().status.clone()
    }

    pub fn enforce_access(&self, access: &ServiceAccess) {
        let peers = access.auth.nodes().into_iter().map(|(peer, _)| peer).chain(
            access
                .ledger
                .guests()
                .into_iter()
                .filter_map(|guest| guest.guest),
        );
        let denied = peers
            .filter(|peer| !clipboard::permitted(access, *peer))
            .map(|peer| *peer.as_bytes())
            .collect();
        self.gate.update_service_policy(
            clipboard::CLIPBOARD_ALPN,
            access.guest_pairs_for(Service::Clipboard),
            denied,
        );

        let access = Arc::new(access.clone());
        let mut state = self.state.lock().unwrap();
        state.permits.retain(|_, permit| permit.update(&access));
        let RelayState {
            latest, permits, ..
        } = &mut *state;
        latest.retain(|peer, _| permits.contains_key(peer));
    }

    fn stop_now(&self) {
        let mut state = self.state.lock().unwrap();
        state.status.enabled = false;
        state.local.retire();
        state.source_cancel.cancel();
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

    async fn authority(
        &self,
        session: &Session,
        peer: VerifyingKey,
    ) -> Result<Arc<PeerPermit>, ClipboardError> {
        let node = session.node.lock().await;
        let services = session.services.lock().await;
        if session.cancel.is_cancelled() {
            return Err(ClipboardError::Stopped);
        }
        let access = services
            .access_shared(&node)
            .map_err(|_| ClipboardError::Denied)?;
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
        loop {
            tokio::select! {
                biased;
                _ = session.cancel.cancelled() => break,
                updated = changes.changed() => {
                    if updated.is_err() { break; }
                    let change = changes.borrow_and_update().clone();
                    if change.owned { continue; }
                    let entry = self.local_changed(change);
                    if let Some(previous) = notification.take() { previous.abort(); }
                    if let Some(entry) = entry {
                        let relay = self.clone();
                        let session = session.clone();
                        notification = Some(tasks.spawn(async move { relay.notify(&session, entry).await; }));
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
                Some(render) = renders.recv() => {
                    let relay = self.clone();
                    let session = session.clone();
                    tasks.spawn(async move { relay.render(&session, render).await; });
                }
                _ = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        tasks.shutdown().await;
    }

    fn local_changed(&self, snapshot: Snapshot) -> Option<EntryRef> {
        let mut state = self.state.lock().unwrap();
        if !state.status.enabled {
            return None;
        }
        if state
            .pending
            .as_ref()
            .is_some_and(|(_, expected)| *expected != snapshot.revision)
            && let Some((entry, _)) = state.pending.take()
        {
            entry.retire();
        }
        if let Some(entry) = state.installed.take() {
            entry.retire();
        }
        state.source_cancel.cancel();
        state.source_cancel = CancellationToken::new();
        state
            .local
            .publish(snapshot.revision, snapshot.formats, Instant::now())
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
        let node = session.node.lock().await;
        let services = session.services.lock().await;
        let Ok(access) = services.access_shared(&node) else {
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
            let (connection, mut stream) = outgoing(session, &permit).await?;
            self.backing(session, entry, None)?;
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
            Err(_) => self.state.lock().unwrap().status.failed += 1,
        }
    }

    pub async fn receive(
        self: &Arc<Self>,
        connection: ServiceTransport,
    ) -> Result<(), ClipboardError> {
        let _slot = self
            .receiving
            .try_acquire()
            .map_err(|_| ClipboardError::Busy)?;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())
            .map_err(|_| ClipboardError::Denied)?;
        let session = self.session();
        let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
        tokio::time::timeout_at(deadline, async {
            let mut stream = connection
                .stream(false)
                .await
                .map_err(|_| ClipboardError::Transport)?;
            let hello = clipboard::read_hello(&mut stream).await;
            let multi_format = hello.as_ref().is_ok_and(|hello| hello.multi_format);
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
            if !multi_format {
                formats.retain(|format| *format == Format::PlainUtf8);
            }
            if let Err(error) = clipboard::write_ready(&mut stream, ready, &formats).await {
                finish(&mut stream)?;
                if !connection.is_member() {
                    connection.wait_for_drain().await;
                }
                return Err(error);
            }
            let session = session.as_ref().ok_or(ClipboardError::Disabled)?;
            let permit = permit?;
            let request = bounded(session, &permit.cancel, deadline.into_std(), async {
                let request = clipboard::receive(&mut stream).await?;
                clipboard::expect_end(&mut stream).await?;
                Ok(request)
            })
            .await?;
            match request {
                Request::Changed { entry } => {
                    let reservation = self.reserve_remote(session, &permit, entry, None);
                    let response = match reservation {
                        Ok(_) => Reply::Observed,
                        Err(ClipboardError::Gone)
                            if self.state.lock().unwrap().latest.get(&peer) == Some(&entry) =>
                        {
                            Reply::Observed
                        }
                        Err(error) => error.into(),
                    };
                    clipboard::send(&mut stream, &response).await?;
                    finish(&mut stream)?;
                    if let Ok((delayed, expected, started)) = reservation {
                        self.get_current(session, &permit, delayed, expected, started)
                            .await;
                    }
                }
                Request::Current => {
                    let response = match self.current_offer(session, &permit, &formats) {
                        Ok(offer) => Reply::Current { offer },
                        Err(error) => error.into(),
                    };
                    let result = bounded(session, &permit.cancel, deadline.into_std(), async {
                        permit.apply(|| Ok(()))?;
                        clipboard::send(&mut stream, &response).await?;
                        if let Reply::Current { offer: Some(offer) } = &response {
                            let local = self.state.lock().unwrap().local.source();
                            self.finish_source(
                                session,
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
                Request::Fetch { entry, format } => {
                    if !formats.contains(&format) {
                        clipboard::send(&mut stream, &Reply::from(ClipboardError::Unsupported))
                            .await?;
                        finish(&mut stream)?;
                        if !connection.is_member() {
                            connection.wait_for_drain().await;
                        }
                        return Err(ClipboardError::Unsupported);
                    }
                    let entry = EntryRef {
                        source: self.state.lock().unwrap().local.source(),
                        version: entry,
                    };
                    let response = self
                        .serve_fetch(
                            session,
                            &permit,
                            entry,
                            format,
                            deadline.into_std(),
                            &mut stream,
                        )
                        .await;
                    if let Err(error) = response {
                        self.state.lock().unwrap().status.failed += 1;
                        return Err(error);
                    }
                }
            }
            if !connection.is_member() {
                connection.wait_for_drain().await;
            }
            Ok(())
        })
        .await
        .unwrap_or(Err(ClipboardError::Transport))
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
                self.state.lock().unwrap().status.failed += 1;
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
        self.state.lock().unwrap().status.served += 1;
        Ok(())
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
        permit.apply(|| Ok(()))?;
        let expected = session.host.observed().revision;
        if observed.is_some_and(|before| before != (expected, state.status.received)) {
            return Err(ClipboardError::Gone);
        }
        if state.latest.get(&permit.peer).is_some_and(|last| {
            last.instance == version.instance && last.generation >= version.generation
        }) {
            return Err(ClipboardError::Gone);
        }
        if let Some(installed) = &state.installed
            && installed.key.source == permit.peer
        {
            installed.retire();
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
                    .install_delayed(delayed.clone(), expected, formats)
                    .await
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
            if result.is_ok() {
                state.local.retire();
                state.source_cancel.cancel();
                state.status.installed += 1;
                if let Some(previous) = state.installed.replace(delayed) {
                    previous.retire();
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
        if result.is_err() {
            state.status.failed += 1;
        }
    }

    async fn render(&self, session: &Session, mut request: RenderRequest) {
        let entry = &request.entry;
        let result = {
            let fetch = async {
                let permit = self.authority(session, entry.key.source).await?;
                let (connection, mut stream) = outgoing(session, &permit).await?;
                entry.apply(|| Ok(()))?;
                send_request(
                    &mut stream,
                    &Request::Fetch {
                        entry: entry.key.version,
                        format: request.format,
                    },
                )
                .await?;
                let body = clipboard::read_body(&mut stream, request.format).await;
                connection.end(b"clipboard data read");
                entry.apply(|| body)
            };
            tokio::select! {
                _ = request.reply.closed() => return,
                result = bounded(session, &entry.cancel, request.deadline, fetch) => result,
            }
        };
        let _ = request.reply.send(result);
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
    let (connection, mut stream) = outgoing(session, permit).await?;
    send_request(&mut stream, &Request::Current).await?;
    let reply = clipboard::receive(&mut stream).await?;
    clipboard::expect_end(&mut stream).await?;
    connection.end(b"clipboard current read");
    match reply {
        Reply::Current { offer } => Ok(offer),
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
) -> Result<(ServiceTransport, DataStream), ClipboardError> {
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
    if let Err(error) = clipboard::open(&mut stream).await {
        connection.end(b"clipboard unavailable");
        return Err(error);
    }
    Ok((connection, stream))
}

fn finish(stream: &mut DataStream) -> Result<(), ClipboardError> {
    stream.finish().map_err(|_| ClipboardError::Transport)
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
        let (render, renders) = mpsc::channel(1);
        let weak = Arc::downgrade(relay);
        let wake = Arc::new(Notify::new());
        let (host, mut changes) = RelayHost::start(
            render,
            wake.clone(),
            Arc::new(move |result| {
                if let Some(relay) = weak.upgrade() {
                    let mut state = relay.state.lock().unwrap();
                    if result.is_ok() {
                        state.status.rendered += 1;
                    } else {
                        state.status.failed += 1;
                    }
                }
            }),
        )?;
        // The startup observation is just a baseline. Do not read or publish it.
        changes.borrow_and_update();
        {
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

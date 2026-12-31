//! Current-entry clipboard relay on node-owned member streams.
#[cfg(test)]
use crate::{business_channel::ChannelError, channel_stream::REPLACE_CARRIER};
use crate::{
    business_channel::{
        BusinessChannel, ChannelContext, ChannelFailure, ChannelReader, ChannelTransport,
        ChannelWriter, OpenBusy, RecoveryExpired,
    },
    channel_stream::{BoundChannel, ReplacementDenied, ReplacementSlot},
    clipboard::{
        self, ClipboardCapability, ClipboardError, ClipboardFileOpen, ClipboardStatus, ENTRY_TTL,
        EntryRef, EntryVersion, FileReceipt, Format, HostRevision, LocalCurrent, OPERATION_TIMEOUT,
        Offer, PASTE_LEASE_TTL, Reply, Request, WireVersion, sanitize_clipboard_error,
    },
    data_stream::{CHUNK_BYTES, DataStream},
    forwarding::ChannelReady,
    native_client::{ClientError, NativeClient, NativeClientRuntime},
    native_file_transfer::NativeFiles,
    native_member_services::{MemberService, ServiceTransport},
    native_network::NativeNetwork,
    native_services::NativeServices,
    resources::ResourceEndpoint,
    service_policy::{Service, ServiceAccess},
    system_clipboard::{
        self, ClipboardHost, DelayedEntry, FileAccess, FileChunk, LocalClipboardHost,
        PasteActivity, PasteLease, PeerPermit, PinnedFileSelection, RenderRequest, Snapshot,
        SourceRead,
    },
};
use futures_util::{StreamExt, stream};
use iroh::{EndpointAddr, EndpointId};
use miocube_core::transport_flow::{FlowEnd, classify_error};
use p2panda_core::VerifyingKey;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    future::Future,
    io,
    sync::{
        Arc, Mutex as SyncMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify, Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_util::{bytes::Bytes, sync::CancellationToken};

const FILE_CHUNK_TIMEOUT: Duration = Duration::from_secs(15);
const CLIPBOARD_FILE_CHUNK_BYTES: usize = 4 * CHUNK_BYTES;
const MAX_PASTE_LEASES: usize = 4;
const MAX_FILE_STREAMS: usize = 8;
const MAX_FILE_RENDERS: usize = 16;
const CLIPBOARD_STOP_BASE: u64 = 16;
const PASTE_RATE_WINDOW: Duration = Duration::from_secs(2);
const PASTE_RATE_IDLE_DECAY: Duration = Duration::from_secs(2);

fn admit_file_render(active: usize, cancel: &CancellationToken) -> bool {
    if active < MAX_FILE_RENDERS {
        return true;
    }
    cancel.cancel();
    false
}

#[cfg(test)]
#[test]
fn file_render_capacity_cancels_only_refused_request() {
    let accepted = CancellationToken::new();
    assert!(admit_file_render(MAX_FILE_RENDERS - 1, &accepted));
    let refused = CancellationToken::new();
    assert!(!admit_file_render(MAX_FILE_RENDERS, &refused));
    assert!(refused.is_cancelled());
    assert!(!accepted.is_cancelled());
}

struct PublishedSelection {
    expires: Instant,
    key: EntryRef,
    pinned: Arc<dyn PinnedFileSelection>,
}

/// All streams opened on a paste share one selection, clock and end signal.
#[derive(Clone)]
struct SourcePaste {
    selection: Arc<PublishedSelection>,
    activity: Arc<PasteActivity>,
    committed: CancellationToken,
    ended: CancellationToken,
}

impl SourcePaste {
    fn new(selection: Arc<PublishedSelection>, ttl: Duration) -> Self {
        Self {
            selection,
            activity: Arc::new(PasteActivity::new(Some(ttl))),
            committed: CancellationToken::new(),
            ended: CancellationToken::new(),
        }
    }

    // A read can race the acknowledgement of the BeginPaste FIN.
    async fn wait_committed(&self) -> Result<(), ClipboardError> {
        tokio::select! {
            biased;
            _ = self.ended.cancelled() => Err(ClipboardError::Gone),
            _ = self.activity.expired() => Err(ClipboardError::Gone),
            _ = self.committed.cancelled() => Ok(()),
        }
    }
}

struct PasteLeaseRecord {
    files_grant: Option<CancellationToken>,
    files_service: Option<CancellationToken>,
    permit: Arc<PeerPermit>,
    paste: SourcePaste,
}

impl PasteLeaseRecord {
    fn matches(&self, permit: &Arc<PeerPermit>, key: EntryRef) -> bool {
        Arc::ptr_eq(&self.permit, permit) && self.paste.selection.key == key
    }
}

#[derive(Default)]
struct PasteRateTracker {
    generation: u64,
    active_streams: usize,
    total_bytes: u64,
    samples: VecDeque<(Instant, u64)>,
    last_progress: Option<Instant>,
}

impl PasteRateTracker {
    fn begin_stream(&mut self, now: Instant) -> u64 {
        self.active_streams += 1;
        if self.samples.is_empty() {
            self.samples.push_back((now, self.total_bytes));
        }
        self.generation
    }

    fn record_bytes(&mut self, generation: u64, bytes: u64, now: Instant) {
        if self.generation != generation || bytes == 0 {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.last_progress = Some(now);
        if self.samples.is_empty() {
            self.samples.push_back((now, self.total_bytes - bytes));
        }
        self.samples.push_back((now, self.total_bytes));
        self.prune(now);
    }

    fn end_stream(&mut self, generation: u64) {
        if self.generation != generation {
            return;
        }
        self.active_streams = self.active_streams.saturating_sub(1);
        if self.active_streams == 0 {
            self.samples.clear();
            self.last_progress = None;
        }
    }

    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.active_streams = 0;
        self.samples.clear();
        self.last_progress = None;
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(PASTE_RATE_WINDOW).unwrap_or(now);
        while self.samples.len() > 2 && self.samples[1].0 < cutoff {
            self.samples.pop_front();
        }
    }

    fn snapshot(&self, now: Instant) -> (bool, u64) {
        if self.active_streams == 0 {
            return (false, 0);
        }
        let Some(last_progress) = self.last_progress else {
            return (true, 0);
        };
        if now.saturating_duration_since(last_progress) >= PASTE_RATE_IDLE_DECAY {
            return (true, 0);
        }
        let (Some(&(first_time, first_bytes)), Some(&(last_time, last_bytes))) =
            (self.samples.front(), self.samples.back())
        else {
            return (true, 0);
        };
        let delta = last_bytes.saturating_sub(first_bytes);
        if delta == 0 {
            return (true, 0);
        }
        let span = last_time
            .saturating_duration_since(first_time)
            .max(Duration::from_millis(50));
        let rate = (delta as f64 / span.as_secs_f64()).round() as u64;
        (true, rate)
    }
}

struct ActivePasteStream<'a> {
    relay: &'a NativeClipboard,
    generation: u64,
}

impl<'a> ActivePasteStream<'a> {
    fn start(relay: &'a NativeClipboard) -> Self {
        let generation = relay
            .state
            .lock()
            .unwrap()
            .paste_rate
            .begin_stream(Instant::now());
        Self { relay, generation }
    }

    fn record(&self, bytes: u64) {
        let mut state = self.relay.state.lock().unwrap();
        state.status.body_bytes = state.status.body_bytes.saturating_add(bytes);
        state
            .paste_rate
            .record_bytes(self.generation, bytes, Instant::now());
    }
}

impl Drop for ActivePasteStream<'_> {
    fn drop(&mut self) {
        self.relay
            .state
            .lock()
            .unwrap()
            .paste_rate
            .end_stream(self.generation);
    }
}

type ClipboardChannelKey = (EndpointId, String);
type ActiveTransport = Arc<SyncMutex<Option<ServiceTransport>>>;

struct ActiveFileChannel {
    slot: ReplacementSlot<(ServiceTransport, BoundChannel)>,
    entry: EntryVersion,
    paste_id: Option<String>,
    index: u32,
    offset: u64,
    abort: CancellationToken,
    active_transport: ActiveTransport,
}

impl ActiveFileChannel {
    fn reserve(
        &mut self,
        open: &ClipboardFileOpen,
    ) -> Result<mpsc::OwnedPermit<(ServiceTransport, BoundChannel)>, ChannelReady> {
        if self.entry != open.entry
            || self.paste_id != open.paste_id
            || self.index != open.index
            || self.offset != open.offset
        {
            return Err(ChannelReady::Rejected);
        }
        self.slot
            .reserve(
                &open.channel,
                self.abort.is_cancelled().then_some(ChannelReady::Ended),
            )
            .map_err(ReplacementDenied::into_ready)
    }
}

struct ChannelRegistration<'a> {
    relay: &'a NativeClipboard,
    key: ClipboardChannelKey,
}

impl Drop for ChannelRegistration<'_> {
    fn drop(&mut self) {
        self.relay.file_channels.lock().unwrap().remove(&self.key);
    }
}

impl Drop for PasteLeaseRecord {
    fn drop(&mut self) {
        self.paste.ended.cancel();
    }
}

/// Occupying a slot always creates its rollback owner. Only a delivered
/// reply admits body reads; cancellation at any await releases the pin.
struct PasteReservation<'a> {
    relay: &'a NativeClipboard,
    permit: &'a Arc<PeerPermit>,
    paste_id: String,
    ttl: Duration,
    committed: CancellationToken,
}

impl PasteReservation<'_> {
    async fn deliver(self, stream: &mut DataStream) -> Result<(), ClipboardError> {
        let reply = Reply::PasteLease {
            paste_id: self.paste_id.clone(),
            expires_ms: self.ttl.as_millis().min(u128::from(u64::MAX)) as u64,
        };
        clipboard::send(stream, &reply).await?;
        self.permit.apply(|| finish(stream))?;
        stream
            .wait_until_sent()
            .await
            .map_err(|_| ClipboardError::Transport)?;
        self.committed.cancel();
        Ok(())
    }
}

impl Drop for PasteReservation<'_> {
    fn drop(&mut self) {
        if !self.committed.is_cancelled() {
            self.relay.rollback_paste_lease(self.permit, &self.paste_id);
        }
    }
}

struct ClipboardCarrier(ServiceTransport);

impl ChannelTransport for ClipboardCarrier {
    fn network_interrupted(&self) -> bool {
        self.0.network_interrupted()
    }

    fn application_stop(&self, code: u64) -> bool {
        code >= CLIPBOARD_STOP_BASE
    }
}

struct PendingInstall {
    entry: Arc<DelayedEntry>,
    expected: HostRevision,
    previous_latest: Option<EntryVersion>,
}

fn restore_latest(latest: &mut BTreeMap<VerifyingKey, EntryVersion>, pending: &PendingInstall) {
    if latest.get(&pending.entry.key.source) == Some(&pending.entry.key.version) {
        match pending.previous_latest {
            Some(previous) => {
                latest.insert(pending.entry.key.source, previous);
            }
            None => {
                latest.remove(&pending.entry.key.source);
            }
        }
    }
}

fn should_rollback_latest(error: ClipboardError) -> bool {
    matches!(
        error,
        ClipboardError::Transport
            | ClipboardError::Unavailable
            | ClipboardError::SourceUnavailable
            | ClipboardError::Read
            | ClipboardError::Busy
            | ClipboardError::Write
            | ClipboardError::Denied
            | ClipboardError::Disabled
            | ClipboardError::Stopped
    )
}

struct RelayState {
    status: ClipboardStatus,
    local: LocalCurrent,
    access: Option<Arc<ServiceAccess>>,
    enforced_pullable_peers: std::collections::BTreeSet<VerifyingKey>,
    source_cancel: CancellationToken,
    current_files: Option<Arc<PublishedSelection>>,
    paste_leases: BTreeMap<String, PasteLeaseRecord>,
    paste_rate: PasteRateTracker,
    permits: BTreeMap<VerifyingKey, Arc<PeerPermit>>,
    latest: BTreeMap<VerifyingKey, EntryVersion>,
    pending: Option<PendingInstall>,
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
    host: Arc<dyn ClipboardHost>,
    node: Arc<Mutex<NativeNetwork>>,
    services: Arc<Mutex<NativeServices>>,
    resources: Arc<ResourceEndpoint>,
    wake: Arc<Notify>,
    pull: Notify,
    pull_peers: SyncMutex<BTreeSet<VerifyingKey>>,
    deadlines_changed: Notify,
    cancel: CancellationToken,
}

struct Running {
    session: Arc<Session>,
    task: JoinHandle<()>,
}

#[cfg(any(target_os = "android", test))]
struct HostSessionGuard(Arc<dyn ClipboardHost>);

#[cfg(any(target_os = "android", test))]
impl Drop for HostSessionGuard {
    fn drop(&mut self) {
        self.0.stop_session();
    }
}

struct FileChannelRuntime {
    accepting: bool,
    cancel: CancellationToken,
    tasks: JoinSet<()>,
}

pub type ClipboardCapabilityProbe = Arc<dyn Fn() -> ClipboardCapability + Send + Sync>;

pub(crate) struct NativeClipboard {
    state: SyncMutex<RelayState>,
    allow_images: AtomicBool,
    capability_probe: SyncMutex<Option<ClipboardCapabilityProbe>>,
    running: SyncMutex<Option<Running>>,
    setup: Mutex<()>,
    starting: SyncMutex<CancellationToken>,
    receiving: Semaphore,
    file_streams: Semaphore,
    file_channels: SyncMutex<BTreeMap<ClipboardChannelKey, ActiveFileChannel>>,
    file_channel_runtime: SyncMutex<FileChannelRuntime>,
    channel_budget: SyncMutex<Arc<ChannelContext>>,
    gate: crate::admission_gate::AdmissionGate,
    files: Arc<NativeFiles>,
    #[cfg(test)]
    test_paste_lease_ttl: SyncMutex<Option<Duration>>,
    #[cfg(test)]
    test_recovery_gate: SyncMutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<io::Result<()>>,
        )>,
    >,
    #[cfg(test)]
    test_lost_ready: SyncMutex<VecDeque<tokio::sync::oneshot::Sender<ActiveTransport>>>,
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
        channel_budget: Arc<ChannelContext>,
        probe: Option<ClipboardCapabilityProbe>,
    ) -> Arc<Self> {
        let capability = probe
            .as_ref()
            .map_or_else(system_clipboard::capability, |probe| probe());
        Arc::new(Self {
            state: SyncMutex::new(RelayState {
                status: ClipboardStatus::new(capability),
                local: LocalCurrent::new(local, rand::random()),
                access: None,
                enforced_pullable_peers: std::collections::BTreeSet::new(),
                source_cancel: CancellationToken::new(),
                current_files: None,
                paste_leases: BTreeMap::new(),
                paste_rate: PasteRateTracker::default(),
                permits: BTreeMap::new(),
                latest: BTreeMap::new(),
                pending: None,
                installed: None,
            }),
            allow_images: AtomicBool::new(true),
            capability_probe: SyncMutex::new(probe),
            running: SyncMutex::new(None),
            setup: Mutex::new(()),
            starting: SyncMutex::new(CancellationToken::new()),
            receiving: Semaphore::new(8),
            file_streams: Semaphore::new(MAX_FILE_STREAMS),
            file_channels: SyncMutex::new(BTreeMap::new()),
            file_channel_runtime: SyncMutex::new(FileChannelRuntime {
                accepting: false,
                cancel: {
                    let token = CancellationToken::new();
                    token.cancel();
                    token
                },
                tasks: JoinSet::new(),
            }),
            channel_budget: SyncMutex::new(channel_budget),
            gate,
            files,
            #[cfg(test)]
            test_paste_lease_ttl: SyncMutex::new(None),
            #[cfg(test)]
            test_recovery_gate: SyncMutex::new(None),
            #[cfg(test)]
            test_lost_ready: SyncMutex::new(VecDeque::new()),
        })
    }

    pub(crate) fn set_clipboard_capability_probe(&self, probe: ClipboardCapabilityProbe) {
        *self.capability_probe.lock().unwrap() = Some(probe);
    }

    pub(crate) fn probed_capability(&self) -> Option<ClipboardCapability> {
        let probe = self.capability_probe.lock().unwrap().clone()?;
        Some(probe())
    }

    pub(crate) async fn idle_capability(&self) -> ClipboardCapability {
        match self.probed_capability() {
            Some(capability) => capability,
            None => system_clipboard::current_capability().await,
        }
    }

    pub(crate) async fn status_with_capability(&self) -> ClipboardStatus {
        let mut status = self.status();
        status.capability = if let Some(session) = self.session() {
            status.enabled &= session.host.is_available();
            session.host.capability()
        } else {
            self.idle_capability().await
        };
        status
    }

    fn channel_budget(&self) -> Arc<ChannelContext> {
        self.channel_budget.lock().unwrap().clone()
    }

    fn paste_lease_ttl(&self) -> Duration {
        #[cfg(test)]
        if let Some(ttl) = *self.test_paste_lease_ttl.lock().unwrap() {
            return ttl;
        }
        PASTE_LEASE_TTL
    }

    pub fn status(&self) -> ClipboardStatus {
        let state = self.state.lock().unwrap();
        let now = Instant::now();
        let mut status = state.status.clone();
        let (paste_active, paste_rate_bytes_per_sec) = state.paste_rate.snapshot(now);
        status.paste_active = paste_active;
        status.paste_rate_bytes_per_sec = paste_rate_bytes_per_sec;
        let live = state.installed.as_ref().map_or_else(
            || state.local.offer(now).is_some(),
            |entry| entry.apply(|| Ok(())).is_ok(),
        );
        if !live {
            status.current_formats.clear();
        }
        status
    }

    pub fn enforce_access(&self, access: &ServiceAccess) {
        self.enforce_shared_access(Arc::new(access.clone()));
    }

    pub(crate) fn enforce_shared_access(&self, access: Arc<ServiceAccess>) {
        let peers: Vec<VerifyingKey> = access
            .auth
            .nodes()
            .into_iter()
            .map(|(peer, _)| peer)
            .chain(
                access
                    .ledger
                    .guests()
                    .into_iter()
                    .filter_map(|guest| guest.guest),
            )
            .collect();
        let denied: std::collections::HashSet<_> = peers
            .iter()
            .copied()
            .filter(|peer| !clipboard::permitted(&access, *peer))
            .map(|peer| *peer.as_bytes())
            .collect();
        let guests = access.guest_pairs_for(Service::Clipboard);
        for alpn in clipboard::CLIPBOARD_ALPNS {
            self.gate
                .update_service_policy(alpn, guests.clone(), denied.clone());
        }

        let mut state = self.state.lock().unwrap();
        let access = Self::cache_latest_access(&mut state, access);
        let next_pullable: std::collections::BTreeSet<VerifyingKey> = peers
            .iter()
            .copied()
            .filter(|peer| {
                *peer != access.local
                    && clipboard::permitted(&access, *peer)
                    && system_clipboard::source_allows(&access, *peer, Service::Clipboard)
            })
            .collect();
        let newly_pullable: Vec<_> = next_pullable
            .difference(&state.enforced_pullable_peers)
            .copied()
            .collect();
        state.enforced_pullable_peers = next_pullable;
        state.permits.retain(|_, permit| permit.update(&access));
        Self::prune_paste_leases(&mut state);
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
            .is_some_and(|pending_install| source_revoked(pending_install.entry.key.source))
            && let Some(pending_install) = pending.take()
        {
            pending_install.entry.retire();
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
        drop(state);
        let revoked_channels: Vec<(ActiveFileChannel, ClipboardError)> = {
            let mut channels = self.file_channels.lock().unwrap();
            let revoke_keys: Vec<(ClipboardChannelKey, ClipboardError)> = channels
                .keys()
                .filter_map(|key| {
                    let (remote, _) = key;
                    match VerifyingKey::from_bytes(remote.as_bytes()) {
                        Err(_) => Some((key.clone(), ClipboardError::Denied)),
                        Ok(peer) => {
                            if denied.contains(peer.as_bytes())
                                || !access.can_contact_service(Service::Clipboard, peer)
                            {
                                Some((key.clone(), ClipboardError::Denied))
                            } else if !access.permits_service(Service::Files, peer) {
                                Some((key.clone(), ClipboardError::FilesDenied))
                            } else {
                                None
                            }
                        }
                    }
                })
                .collect();
            revoke_keys
                .into_iter()
                .filter_map(|(key, reason)| channels.remove(&key).map(|ch| (ch, reason)))
                .collect()
        };
        for (channel, reason) in revoked_channels {
            channel.abort.cancel();
            if let Some(transport) = channel.active_transport.lock().unwrap().as_ref() {
                transport.abort(clipboard_stop_code(reason), b"clipboard access revoked");
            }
        }
        if let Some(session) = self.session() {
            if clear_retired {
                session.host.clear_retired();
            }
            if !newly_pullable.is_empty() {
                session.pull_peers.lock().unwrap().extend(newly_pullable);
                session.pull.notify_one();
            }
        }
    }

    fn stop_now(&self) {
        std::mem::take(&mut *self.starting.lock().unwrap()).cancel();
        #[cfg(any(target_os = "android", test))]
        if let Some(session) = self.session() {
            session.host.stop_session();
        }
        let mut state = self.state.lock().unwrap();
        state.status.enabled = false;
        state.status.current_formats.clear();
        state.local.retire();
        state.source_cancel.cancel();
        state.current_files = None;
        state.enforced_pullable_peers.clear();
        state.paste_leases.clear();
        state.paste_rate.reset();
        if let Some(pending) = state.pending.take() {
            pending.entry.retire();
        }
        if let Some(installed) = state.installed.take() {
            installed.retire();
        }
        for permit in std::mem::take(&mut state.permits).into_values() {
            permit.revoke();
        }
        state.latest.clear();
        drop(state);
        {
            let mut runtime = self.file_channel_runtime.lock().unwrap();
            runtime.accepting = false;
            runtime.cancel.cancel();
        }
        let active_channels: Vec<ActiveFileChannel> =
            std::mem::take(&mut *self.file_channels.lock().unwrap())
                .into_values()
                .collect();
        for channel in active_channels {
            channel.abort.cancel();
            if let Some(transport) = channel.active_transport.lock().unwrap().as_ref() {
                transport.abort(
                    clipboard_stop_code(ClipboardError::Stopped),
                    b"clipboard stopped",
                );
            }
        }
        if let Some(running) = self.running.lock().unwrap().as_ref() {
            running.session.cancel.cancel();
            running.session.host.clear_retired();
        }
    }

    /// Retires user-session clipboard state when the Conn #3 clipboard
    /// backend disappears. The relay remains configured for reattach.
    pub(crate) fn retire_companion_state(&self) {
        let host_capability = self.session().map(|s| s.host.capability());
        let mut state = self.state.lock().unwrap();
        state.status.current_formats.clear();
        if let Some(cap) = host_capability {
            state.status.capability = cap;
        }
        state.local.retire();
        state.source_cancel.cancel();
        state.source_cancel = CancellationToken::new();
        state.current_files = None;
        state.enforced_pullable_peers.clear();
        state.paste_leases.clear();
        state.paste_rate.reset();
        if let Some(pending) = state.pending.take() {
            restore_latest(&mut state.latest, &pending);
            pending.entry.retire();
        }
        if let Some(installed) = state.installed.take() {
            installed.retire();
        }
        drop(state);

        let active_channels: Vec<ActiveFileChannel> =
            std::mem::take(&mut *self.file_channels.lock().unwrap())
                .into_values()
                .collect();
        for channel in active_channels {
            channel.abort.cancel();
            if let Some(transport) = channel.active_transport.lock().unwrap().as_ref() {
                transport.abort(
                    clipboard_stop_code(ClipboardError::Unavailable),
                    b"clipboard companion unavailable",
                );
            }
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
        let mut file_tasks = std::mem::take(&mut self.file_channel_runtime.lock().unwrap().tasks);
        while file_tasks.join_next().await.is_some() {}
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.running
            .lock()
            .unwrap()
            .as_ref()
            .map(|state| state.session.clone())
    }

    fn cache_latest_access(
        state: &mut RelayState,
        candidate: Arc<ServiceAccess>,
    ) -> Arc<ServiceAccess> {
        let replace = match &state.access {
            None => true,
            Some(current) => {
                current.local != candidate.local
                    || (candidate.auth.headers().len() >= current.auth.headers().len()
                        && candidate.ledger.records().len() >= current.ledger.records().len()
                        && (
                            candidate.auth.headers().len(),
                            candidate.ledger.records().len(),
                        ) != (current.auth.headers().len(), current.ledger.records().len()))
            }
        };
        if replace {
            state.access = Some(candidate.clone());
            candidate
        } else {
            state.access.clone().unwrap_or(candidate)
        }
    }

    fn permitted(
        &self,
        access: Arc<ServiceAccess>,
        peer: VerifyingKey,
    ) -> Result<Arc<PeerPermit>, ClipboardError> {
        let mut state = self.state.lock().unwrap();
        let access = state.access.clone().unwrap_or(access);
        if !access.can_contact_service(Service::Clipboard, peer)
            || !clipboard::permitted(&access, peer)
        {
            return Err(ClipboardError::Denied);
        }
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
            return Ok(Self::cache_latest_access(
                &mut self.state.lock().unwrap(),
                access,
            ));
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
        Ok(Self::cache_latest_access(
            &mut self.state.lock().unwrap(),
            access,
        ))
    }

    async fn authority(
        &self,
        session: &Session,
        peer: VerifyingKey,
    ) -> Result<Arc<PeerPermit>, ClipboardError> {
        let access = self.current_access(session).await?;
        self.permitted(access, peer)
    }

    // Arm only resources which hold pins. Recheck extended leases when
    // their previous deadline fires; a new pin wakes us immediately.
    async fn wait_for_expiry(&self, session: &Session) {
        let (deadline, cancellations) = {
            let state = self.state.lock().unwrap();
            let files = state
                .current_files
                .as_ref()
                .map(|files| tokio::time::Instant::from_std(files.expires));
            let deadline = state
                .paste_leases
                .values()
                .map(|lease| lease.paste.activity.deadline())
                .chain(files)
                .min();
            let cancellations: Vec<_> = state
                .paste_leases
                .values()
                .flat_map(|lease| lease.files_grant.iter().chain(&lease.files_service))
                .cloned()
                .collect();
            (deadline, cancellations)
        };
        let mut revoked = stream::iter(cancellations)
            .map(|token| async move { token.cancelled().await })
            .buffer_unordered(MAX_PASTE_LEASES * 2);
        tokio::select! {
            _ = session.deadlines_changed.notified() => return,
            Some(()) = revoked.next() => {}
            _ = async {
                if let Some(at) = deadline {
                    tokio::time::sleep_until(at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
        let mut state = self.state.lock().unwrap();
        if state
            .current_files
            .as_ref()
            .is_some_and(|files| Instant::now() >= files.expires)
        {
            state.current_files = None;
        }
        Self::prune_paste_leases(&mut state);
    }

    async fn monitor(
        self: Arc<Self>,
        session: Arc<Session>,
        mut changes: watch::Receiver<Snapshot>,
        mut renders: mpsc::Receiver<RenderRequest>,
        #[cfg(any(target_os = "android", test))] host_session: HostSessionGuard,
    ) {
        let mut tasks = JoinSet::new();
        let mut file_renders = JoinSet::new();
        let mut notification: Option<tokio::task::AbortHandle> = None;
        loop {
            tokio::select! {
                biased;
                _ = session.cancel.cancelled() => break,
                _ = self.wait_for_expiry(&session) => {}
                _ = file_renders.join_next(), if !file_renders.is_empty() => {}
                _ = tasks.join_next(), if !tasks.is_empty() => {}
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
                        let pinned = if change.formats.contains(&Format::FileSelection) {
                            session
                                .host
                                .pin_file_selection(change.revision)
                                .await
                                .map(Some)
                        } else {
                            Ok(None)
                        };
                        if let Some(entry) = relay.local_changed(&session, change, pinned) {
                            relay.notify(&session, entry).await;
                        }
                    }));
                }
                _ = session.pull.notified() => {
                    let peers = std::mem::take(&mut *session.pull_peers.lock().unwrap());
                    let relay = self.clone();
                    let session = session.clone();
                    tasks.spawn(async move {
                        let relay = &relay;
                        let session = &session;
                        stream::iter(peers).for_each_concurrent(None, |peer| async move {
                            if let Ok(permit) = relay.authority(session, peer).await {
                                relay.refresh_current(session, permit).await;
                            }
                        }).await;
                    });
                }
                _ = session.wake.notified() => {
                    if !session.host.is_available() { continue; }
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
                    let queue = if let RenderRequest::FileStream { access, cancel, .. } = &render {
                        if !admit_file_render(file_renders.len(), cancel) {
                            access.fail(ClipboardError::Busy);
                            if let Ok(mut state) = self.state.lock() {
                                state.record_failure(ClipboardError::Busy);
                            }
                            continue;
                        }
                        &mut file_renders
                    } else {
                        &mut tasks
                    };
                    let relay = self.clone();
                    let session = session.clone();
                    queue.spawn(async move { relay.render(&session, render).await; });
                }
            }
        }
        #[cfg(any(target_os = "android", test))]
        drop(host_session);
        tokio::join!(tasks.shutdown(), file_renders.shutdown());
    }

    pub fn set_allow_images(&self, allow: bool) {
        self.allow_images.store(allow, Ordering::Release);
    }

    pub fn allow_images(&self) -> bool {
        self.allow_images.load(Ordering::Acquire)
    }

    fn format_allowed(&self, format: Format) -> bool {
        format != Format::ImagePng || self.allow_images()
    }

    fn local_changed(
        &self,
        session: &Session,
        mut snapshot: Snapshot,
        file_selection: Result<Option<Arc<dyn PinnedFileSelection>>, ClipboardError>,
    ) -> Option<EntryRef> {
        let mut state = self.state.lock().unwrap();
        if !state.status.enabled
            || session.cancel.is_cancelled()
            || !session.host.is_available()
            || !session.host.still_current(snapshot.revision)
        {
            return None;
        }
        snapshot
            .formats
            .retain(|format| self.format_allowed(*format));
        let pinned = match file_selection {
            Ok(pinned) => pinned,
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
            .is_some_and(|pending| pending.expected != snapshot.revision)
            && let Some(pending) = state.pending.take()
        {
            pending.entry.retire();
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
        state.current_files = published.zip(pinned).map(|(key, pinned)| {
            Arc::new(PublishedSelection {
                key,
                pinned,
                expires: now + ENTRY_TTL,
            })
        });
        session.deadlines_changed.notify_one();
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
        if format.is_some_and(|format| !self.format_allowed(format) || !state.local.advertises(format)) {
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
                clipboard::expect_end(&mut stream).await?;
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
            Request::BeginPaste { .. }
                | Request::RenewPaste { .. }
                | Request::EndPaste { .. }
                | Request::CheckSelection { .. }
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
                Request::BeginPaste { entry } => {
                    self.reply_begin_paste(&session, &permit, entry, &mut stream)
                        .await?;
                }
                Request::RenewPaste { paste_id } => {
                    let response = match self.renew_paste_lease(&permit, &paste_id) {
                        Ok(remaining) => Reply::PasteLease {
                            paste_id,
                            expires_ms: remaining.as_millis().min(u128::from(u64::MAX)) as u64,
                        },
                        Err(error) => error.into(),
                    };
                    clipboard::send(&mut stream, &response).await?;
                    permit.apply(|| finish(&mut stream))?;
                }
                Request::EndPaste { paste_id } => {
                    let response = match self.end_paste_lease(&permit, &paste_id) {
                        Ok(()) => Reply::PasteEnded,
                        Err(error) => error.into(),
                    };
                    clipboard::send(&mut stream, &response).await?;
                    permit.apply(|| finish(&mut stream))?;
                }
                Request::Fetch { entry, format } => {
                    if !formats.contains(&format) || !self.format_allowed(format) {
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
        if !session.host.is_available() {
            return Err(ClipboardError::Unavailable);
        }
        let state = self.state.lock().unwrap();
        permit.apply(|| {
            let local = &state.local;
            Ok(local.offer(Instant::now()).and_then(|mut offer| {
                offer
                    .formats
                    .retain(|format| formats.contains(format) && self.format_allowed(*format));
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

    fn prune_paste_leases(state: &mut RelayState) {
        state.paste_leases.retain(|_, lease| {
            lease.paste.activity.live()
                && !lease
                    .files_grant
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                && !lease
                    .files_service
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                && lease.permit.apply(|| Ok(())).is_ok()
        });
    }

    fn file_selection(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
    ) -> Result<Arc<PublishedSelection>, ClipboardError> {
        if !session.host.is_available() {
            return Err(ClipboardError::Unavailable);
        }
        let mut state = self.state.lock().unwrap();
        permit.apply(|| Ok(()))?;
        Self::prune_paste_leases(&mut state);
        let key = EntryRef {
            source: state.local.source(),
            version: entry,
        };
        if let Some(selection) = Self::current_file_selection(&state, session, key) {
            return Ok(selection);
        }
        state
            .paste_leases
            .values()
            .find(|lease| lease.matches(permit, key) && lease.paste.committed.is_cancelled())
            .map(|lease| lease.paste.selection.clone())
            .ok_or(ClipboardError::Gone)
    }

    fn source_paste(
        &self,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
        paste_id: &str,
    ) -> Result<SourcePaste, ClipboardError> {
        let mut state = self.state.lock().unwrap();
        Self::prune_paste_leases(&mut state);
        let key = EntryRef {
            source: state.local.source(),
            version: entry,
        };
        state
            .paste_leases
            .get(paste_id)
            .filter(|lease| lease.matches(permit, key))
            .map(|lease| lease.paste.clone())
            .ok_or(ClipboardError::Gone)
    }

    async fn file_selection_for_channel(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
        paste_id: Option<&str>,
    ) -> Result<SourcePaste, ClipboardError> {
        if !session.host.is_available() {
            return Err(ClipboardError::Unavailable);
        }
        permit.apply(|| Ok(()))?;
        if let Some(id) = paste_id {
            let paste = self.source_paste(permit, entry, id)?;
            paste.wait_committed().await?;
            return Ok(paste);
        }
        let state = self.state.lock().unwrap();
        let key = EntryRef {
            source: state.local.source(),
            version: entry,
        };
        let selection =
            Self::current_file_selection(&state, session, key).ok_or(ClipboardError::Gone)?;
        let paste = SourcePaste::new(selection, clipboard::PASTE_TIMEOUT);
        paste.committed.cancel();
        Ok(paste)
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

    async fn reply_begin_paste(
        &self,
        session: &Session,
        permit: &Arc<PeerPermit>,
        entry: EntryVersion,
        stream: &mut DataStream,
    ) -> Result<(), ClipboardError> {
        match self.reserve_paste(session, permit, entry) {
            Ok(reservation) => reservation.deliver(stream).await,
            Err(error) => {
                clipboard::send(stream, &Reply::from(error)).await?;
                permit.apply(|| finish(stream))
            }
        }
    }

    fn reserve_paste<'a>(
        &'a self,
        session: &Session,
        permit: &'a Arc<PeerPermit>,
        entry: EntryVersion,
    ) -> Result<PasteReservation<'a>, ClipboardError> {
        if !session.host.is_available() {
            return Err(ClipboardError::Unavailable);
        }
        let ttl = self.paste_lease_ttl();
        let mut state = self.state.lock().unwrap();
        permit.apply(|| Ok(()))?;
        Self::prune_paste_leases(&mut state);
        if state.paste_leases.len() >= MAX_PASTE_LEASES {
            return Err(ClipboardError::Busy);
        }
        let key = EntryRef {
            source: state.local.source(),
            version: entry,
        };
        let selection =
            Self::current_file_selection(&state, session, key).ok_or(ClipboardError::Gone)?;
        let paste_id = hex::encode(rand::random::<[u8; 16]>());
        let paste = SourcePaste::new(selection, ttl);
        let committed = paste.committed.clone();
        state.paste_leases.insert(
            paste_id.clone(),
            PasteLeaseRecord {
                files_grant: Some(permit.file_cancel_token()).filter(|token| !token.is_cancelled()),
                files_service: self.files.clipboard_read_authority(),
                paste,
                permit: permit.clone(),
            },
        );
        session.deadlines_changed.notify_one();
        Ok(PasteReservation {
            relay: self,
            permit,
            paste_id,
            ttl,
            committed,
        })
    }

    fn renew_paste_lease(
        &self,
        permit: &Arc<PeerPermit>,
        paste_id: &str,
    ) -> Result<Duration, ClipboardError> {
        let ttl = self.paste_lease_ttl();
        let mut state = self.state.lock().unwrap();
        permit.apply(|| Ok(()))?;
        Self::prune_paste_leases(&mut state);
        let Some(lease) = state
            .paste_leases
            .get_mut(paste_id)
            .filter(|lease| Arc::ptr_eq(&lease.permit, permit))
        else {
            return Err(ClipboardError::Gone);
        };
        lease.paste.activity.renew(ttl)?;
        Ok(ttl)
    }

    fn rollback_paste_lease(&self, permit: &Arc<PeerPermit>, paste_id: &str) {
        let mut state = self.state.lock().unwrap();
        if state
            .paste_leases
            .get(paste_id)
            .is_some_and(|lease| Arc::ptr_eq(&lease.permit, permit))
        {
            state.paste_leases.remove(paste_id);
        }
    }

    fn end_paste_lease(
        &self,
        permit: &Arc<PeerPermit>,
        paste_id: &str,
    ) -> Result<(), ClipboardError> {
        let mut state = self.state.lock().unwrap();
        permit.apply(|| Ok(()))?;
        Self::prune_paste_leases(&mut state);
        if state
            .paste_leases
            .get(paste_id)
            .is_some_and(|lease| Arc::ptr_eq(&lease.permit, permit))
        {
            state.paste_leases.remove(paste_id);
        }
        Ok(())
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
            let wire = selection.pinned.clone().manifest().await?.to_wire()?;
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

    /// Spawns a paired `ClipboardFileChannel` stream (initial open or carrier replacement)
    /// into the clipboard service's owned task set so slow transfers do not hold a member
    /// stream handler slot and service shutdown cancels in-flight file channels cleanly.
    pub(crate) fn receive_file_channel(self: &Arc<Self>, connection: ServiceTransport) {
        let mut runtime = self.file_channel_runtime.lock().unwrap();
        while runtime.tasks.try_join_next().is_some() {}
        if !runtime.accepting {
            drop(runtime);
            connection.abort(
                clipboard_stop_code(ClipboardError::Disabled),
                b"clipboard disabled",
            );
            return;
        }
        if runtime.tasks.len() >= MAX_FILE_STREAMS * 3 {
            drop(runtime);
            connection.abort(
                clipboard_stop_code(ClipboardError::Busy),
                b"clipboard file channel busy",
            );
            return;
        }
        let shutdown = runtime.cancel.clone();
        let relay = self.clone();
        runtime.tasks.spawn(async move {
            relay
                .serve_file_channel_connection(connection, shutdown)
                .await;
        });
    }

    async fn serve_file_channel_connection(
        self: &Arc<Self>,
        connection: ServiceTransport,
        shutdown: CancellationToken,
    ) {
        let remote = connection.remote_id();
        let Ok(Some(mut pair)) = connection.take_channel() else {
            return;
        };
        let open = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            result = tokio::time::timeout(
                OPERATION_TIMEOUT,
                pair.control.read_control::<ClipboardFileOpen>(),
            ) => match result {
                Ok(Ok(open)) => open,
                _ => return,
            },
        };
        if pair.attempt.matches(&open.channel).is_err() {
            let _ = pair.finish_open(ChannelReady::OpenOutcomeUnknown).await;
            return;
        }
        let Ok(peer) = VerifyingKey::from_bytes(remote.as_bytes()) else {
            let _ = pair.finish_open(ChannelReady::Rejected).await;
            return;
        };

        if open.channel.resume {
            let key = (remote, open.channel.id.clone());
            let authorized_permit = match self.session() {
                Some(session) if session.host.is_available() => {
                    match self.authority(&session, peer).await {
                        Ok(permit) => {
                            let allowed = self.state.lock().unwrap().status.enabled
                                && permit
                                    .apply_files(|| {
                                        self.files
                                            .enabled()
                                            .then_some(())
                                            .ok_or(ClipboardError::FilesDisabled)
                                    })
                                    .is_ok();
                            allowed.then_some(permit)
                        }
                        Err(_) => None,
                    }
                }
                _ => None,
            };
            let Some(permit) = authorized_permit else {
                if let Some(active) = self.file_channels.lock().unwrap().remove(&key) {
                    active.abort.cancel();
                }
                let _ = pair.finish_open(ChannelReady::Rejected).await;
                return;
            };
            if let Some(id) = open.paste_id.as_deref()
                && self.source_paste(&permit, open.entry, id).is_err()
            {
                let _ = pair.finish_open(ChannelReady::Ended).await;
                return;
            }
            let reservation = self
                .file_channels
                .lock()
                .unwrap()
                .get_mut(&key)
                .ok_or(ChannelReady::Ended)
                .and_then(|active| active.reserve(&open));
            match reservation {
                Ok(slot) => {
                    slot.send((connection, pair));
                }
                Err(ready) => {
                    let _ = pair.finish_open(ready).await;
                }
            }
            return;
        }

        let (slot, replacements) = match pair.open_slot(&open.channel) {
            Ok(channel) => channel,
            Err(ready) => {
                let _ = pair.finish_open(ready).await;
                return;
            }
        };
        let Ok(_file_slot) = self.file_streams.try_acquire() else {
            let _ = pair.finish_open(ChannelReady::Busy).await;
            return;
        };

        let key = (remote, open.channel.id.clone());
        let budget = self.channel_budget();
        let channel = Arc::new(BusinessChannel::file_transfer(budget));
        let (writer, reader) = BusinessChannel::direct_io(channel.clone());
        let abort_driver = shutdown.child_token();
        let active_transport = Arc::new(SyncMutex::new(Some(connection.clone())));
        let duplicate = {
            let mut channels = self.file_channels.lock().unwrap();
            if channels.contains_key(&key) {
                true
            } else {
                channels.insert(
                    key.clone(),
                    ActiveFileChannel {
                        slot,
                        entry: open.entry,
                        paste_id: open.paste_id.clone(),
                        index: open.index,
                        offset: open.offset,
                        abort: abort_driver.clone(),
                        active_transport: active_transport.clone(),
                    },
                );
                false
            }
        };
        if duplicate {
            let _ = pair.finish_open(ChannelReady::OpenOutcomeUnknown).await;
            return;
        }
        let _registration = ChannelRegistration { relay: self, key };

        #[cfg(test)]
        let before_ready = {
            let relay = Arc::clone(self);
            let transport = Arc::clone(&active_transport);
            // Each attempt owns its future without borrowing the callback or carrier.
            move |_: &ClipboardCarrier| {
                let relay = Arc::clone(&relay);
                let transport = Arc::clone(&transport);
                async move {
                    if let Some(lost) = relay.test_lost_ready.lock().unwrap().pop_front() {
                        let _ = lost.send(transport);
                        return Err(ChannelError::NetworkInterrupted);
                    }
                    Ok(())
                }
            }
        };
        let driver = channel.run_direct(async {
            let network = channel.serve_provider(
                (ClipboardCarrier(connection), pair),
                replacements,
                io::Error::from(io::ErrorKind::ConnectionAborted),
                |next| {
                    let mut current = active_transport.lock().unwrap();
                    if abort_driver.is_cancelled() {
                        return Err(io::Error::from(io::ErrorKind::ConnectionAborted).into());
                    }
                    *current = Some(next.clone());
                    Ok(ClipboardCarrier(next))
                },
                #[cfg(test)]
                before_ready,
                #[cfg(not(test))]
                async |_| Ok(()),
            );
            tokio::select! {
                biased;
                _ = abort_driver.cancelled() => Err(io::Error::from(io::ErrorKind::ConnectionAborted).into()),
                result = network => result.map(drop),
            }
        });

        let body = self.serve_file_channel_body(
            peer,
            open,
            writer,
            reader,
            active_transport.clone(),
            abort_driver.clone(),
        );
        let _ = tokio::join!(driver, body);
    }

    /// Streams one file's bytes over a `BusinessChannel` (`direct_io`) with a single
    /// blocking sequential reader task, 256 KiB chunks, live dual-authority enforcement,
    /// sliding `PasteLease` renewal, and verified client receipt.
    async fn serve_file_channel_body(
        &self,
        peer: VerifyingKey,
        open: ClipboardFileOpen,
        mut writer: ChannelWriter,
        mut reader: ChannelReader,
        active_transport: ActiveTransport,
        abort_driver: CancellationToken,
    ) {
        let Some(session) = self.session() else {
            send_file_channel_unavailable(
                &mut writer,
                &mut reader,
                &abort_driver,
                &active_transport,
                ClipboardError::Disabled,
            )
            .await;
            return;
        };
        if !session.host.is_available() {
            self.state
                .lock()
                .unwrap()
                .record_failure(ClipboardError::Unavailable);
            send_file_channel_unavailable(
                &mut writer,
                &mut reader,
                &abort_driver,
                &active_transport,
                ClipboardError::Unavailable,
            )
            .await;
            return;
        }
        let permit = match self.authority(&session, peer).await {
            Ok(permit) => permit,
            Err(error) => {
                self.state.lock().unwrap().record_failure(error);
                send_file_channel_unavailable(
                    &mut writer,
                    &mut reader,
                    &abort_driver,
                    &active_transport,
                    error,
                )
                .await;
                return;
            }
        };
        if !session.host.formats().contains(&Format::FileSelection) {
            self.state
                .lock()
                .unwrap()
                .record_failure(ClipboardError::Unsupported);
            send_file_channel_unavailable(
                &mut writer,
                &mut reader,
                &abort_driver,
                &active_transport,
                ClipboardError::Unsupported,
            )
            .await;
            return;
        }

        let authorize = || -> Result<(), ClipboardError> {
            if !self.state.lock().unwrap().status.enabled {
                return Err(ClipboardError::Disabled);
            }
            if !session.host.is_available() {
                return Err(ClipboardError::Unavailable);
            }
            permit.apply_files(|| {
                self.files
                    .enabled()
                    .then_some(())
                    .ok_or(ClipboardError::FilesDisabled)
            })
        };

        let opened = bounded(
            &session,
            &permit.cancel,
            Instant::now() + OPERATION_TIMEOUT,
            async {
                authorize()?;
                let file_cancel = self
                    .files
                    .clipboard_read_authority()
                    .ok_or(ClipboardError::FilesDisabled)?;
                let paste = self
                    .file_selection_for_channel(
                        &session,
                        &permit,
                        open.entry,
                        open.paste_id.as_deref(),
                    )
                    .await?;
                let file_stream = paste
                    .selection
                    .pinned
                    .clone()
                    .open_stream(open.index, open.offset)
                    .await?;
                if open.offset > file_stream.size() {
                    return Err(ClipboardError::Protocol);
                }
                authorize()?;
                Ok((file_stream, file_cancel, paste))
            },
        )
        .await;

        let (mut file_stream, file_cancel, paste) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                clipboard::warn_file_failure!(
                    "serve_file_channel",
                    variant = "open",
                    clipboard_error = error.to_string().as_str(),
                    index = open.index
                );
                self.state.lock().unwrap().record_failure(error);
                send_file_channel_unavailable(
                    &mut writer,
                    &mut reader,
                    &abort_driver,
                    &active_transport,
                    error,
                )
                .await;
                return;
            }
        };

        let permit_file_cancel = permit.file_cancel_token();
        let size = file_stream.size();
        let remaining = size - open.offset;
        let mut sent = 0u64;
        let paste_stream = ActivePasteStream::start(self);

        let activity = &paste.activity;
        let send_body = async {
            authorize()?;
            write_channel_frame(&mut writer, &Reply::FileStream { size }).await?;

            while sent < remaining {
                authorize()?;
                let next = tokio::time::timeout(FILE_CHUNK_TIMEOUT, file_stream.next_chunk())
                    .await
                    .map_err(|_| ClipboardError::SourceUnavailable)??;
                let Some(chunk) = next else {
                    return Err(ClipboardError::SourceUnavailable);
                };
                let len = chunk.len() as u64;
                if len == 0 || len > remaining - sent {
                    return Err(ClipboardError::Protocol);
                }
                authorize()?;
                writer
                    .write_bytes(chunk)
                    .await
                    .map_err(|_| ClipboardError::Transport)?;
                sent += len;
                activity.record(open.index, open.offset + sent, false)?;
                paste_stream.record(len);
            }

            let end = tokio::time::timeout(FILE_CHUNK_TIMEOUT, file_stream.next_chunk())
                .await
                .map_err(|_| ClipboardError::SourceUnavailable)??;
            if end.is_some() {
                return Err(ClipboardError::Protocol);
            }

            permit.apply_files(|| {
                if file_cancel.is_cancelled() || !self.files.enabled() {
                    return Err(ClipboardError::FilesDisabled);
                }
                writer.finish().map_err(|_| ClipboardError::Transport)
            })
        };

        let stream_result = async {
            tokio::select! {
                biased;
                _ = paste.ended.cancelled() => return Err(ClipboardError::Gone),
                result = send_body => result?,
            }
            // EndPaste may race the final receipt after the client has verified EOF.
            let FileReceipt::Verified = read_channel_frame(&mut reader).await?;
            if reader
                .read_ready(1)
                .await
                .map_err(|_| ClipboardError::Transport)?
                .is_some()
            {
                return Err(ClipboardError::Protocol);
            }
            authorize()?;
            if open.offset == 0 {
                activity.record(open.index, size, true)?;
            }
            Ok(())
        };

        let stream_result = clipboard::await_paste(stream_result, async {
            tokio::select! {
                biased;
                _ = session.cancel.cancelled() => ClipboardError::Stopped,
                _ = file_cancel.cancelled() => ClipboardError::FilesDisabled,
                _ = permit_file_cancel.cancelled() => permit.apply_files(|| Ok(())).err().unwrap_or(ClipboardError::FilesDenied),
                _ = activity.expired() => ClipboardError::Gone,
            }
        }).await;

        drop(file_stream);
        drop(paste_stream);

        match stream_result {
            Ok(()) => {
                self.state.lock().unwrap().status.served += 1;
            }
            Err(error) => {
                clipboard::warn_file_failure!(
                    "serve_file_channel",
                    variant = "stream",
                    clipboard_error = error.to_string().as_str(),
                    index = open.index,
                    size = size,
                    total = sent
                );
                abort_file_channel(&mut writer, &abort_driver, &active_transport, error);
                self.state.lock().unwrap().record_failure(error);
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
        if !session.host.is_available() {
            return Err(ClipboardError::Unavailable);
        }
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
        if let Some(earlier) = state.pending.take() {
            restore_latest(&mut state.latest, &earlier);
            earlier.entry.retire();
        }
        let previous_latest = state.latest.insert(permit.peer, version);
        state.pending = Some(PendingInstall {
            entry: delayed.clone(),
            expected,
            previous_latest,
        });
        state.status.received += 1;
        Ok((delayed, expected, started))
    }

    /// A newly admitted connection can carry a Current query even if the
    /// receiving desktop missed Changed while asleep.
    pub(crate) async fn member_connected(self: &Arc<Self>, peer: iroh::EndpointId) {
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

    async fn refresh_current(self: &Arc<Self>, session: &Arc<Session>, permit: Arc<PeerPermit>) {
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
        self: &Arc<Self>,
        session: &Arc<Session>,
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
        self: &Arc<Self>,
        session: &Arc<Session>,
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
                formats.retain(|format| {
                    offer.formats.contains(format) && self.format_allowed(*format)
                });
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
        if let Ok(formats) = &result
            && let Some(receipt) = delayed.take_install_receipt()
        {
            // Foreground focus may return long after the fetch RPC. Keep only
            // the reservation, never a contact slot or the Current query lock.
            let relay = self.clone();
            let session = session.clone();
            let formats = formats.clone();
            tokio::spawn(async move {
                let result = tokio::select! {
                    biased;
                    _ = session.cancel.cancelled() => Err(ClipboardError::Stopped),
                    _ = delayed.cancel.cancelled() => Err(ClipboardError::Gone),
                    result = receipt => result.unwrap_or(Err(ClipboardError::Unavailable)),
                    _ = tokio::time::sleep_until(delayed.deadline().into()) => Err(ClipboardError::Gone),
                };
                let expired = result == Err(ClipboardError::Gone);
                relay.settle_install(&session, delayed, result.map(|()| formats));
                if expired {
                    session.host.clear_retired();
                }
            });
            return;
        }
        self.settle_install(session, delayed, result);
    }

    fn settle_install(
        &self,
        session: &Session,
        delayed: Arc<DelayedEntry>,
        result: Result<Vec<Format>, ClipboardError>,
    ) {
        let mut state = self.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.entry, &delayed))
        {
            let pending = state.pending.take().unwrap();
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
            // Non-terminal/transient errors before installation (network loss,
            // locked/unavailable desktop, busy OS clipboard, write/policy/stop)
            // must not permanently deduplicate a still-valid remote version.
            // A newer local copy or a newer announcement wins.
            if result
                .as_ref()
                .err()
                .is_some_and(|error| should_rollback_latest(*error))
                && session.host.observed().revision == pending.expected
            {
                restore_latest(&mut state.latest, &pending);
            }
            // Only the owner of the reservation reports an install failure.
            // A superseded fetch may finish after its successor has settled.
            if let Err(error) = result {
                state.record_failure(error);
            }
        }
        delayed.retire();
    }

    fn retire_denied_installed(
        state: &mut RelayState,
        entry: &Arc<DelayedEntry>,
        error: ClipboardError,
    ) -> bool {
        if error == ClipboardError::Denied
            && state
                .installed
                .as_ref()
                .is_some_and(|installed| Arc::ptr_eq(installed, entry))
        {
            if let Some(installed) = state.installed.take() {
                installed.retire();
            }
            state.status.current_formats.clear();
            true
        } else {
            false
        }
    }

    fn record_entry_failure(
        &self,
        session: &Session,
        entry: &Arc<DelayedEntry>,
        error: ClipboardError,
    ) {
        let clear_retired = {
            let mut state = self.state.lock().unwrap();
            let clear = Self::retire_denied_installed(&mut state, entry, error);
            state.record_failure(error);
            clear
        };
        if clear_retired {
            session.host.clear_retired();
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
                        if !self.format_allowed(format) {
                            return Err(ClipboardError::Unsupported);
                        }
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
                        let clear_retired = {
                            let mut state = self.state.lock().unwrap();
                            let clear = Self::retire_denied_installed(&mut state, &entry, *error);
                            if format == Format::FileSelection {
                                state.record_failure(*error);
                            }
                            clear
                        };
                        if clear_retired {
                            session.host.clear_retired();
                        }
                    }
                }
                let _ = reply.send(result);
            }
            RenderRequest::CheckSelection { entry, reply } => {
                let check = async {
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
                    result
                };
                let result = bounded(
                    session,
                    &entry.permit_cancel(),
                    Instant::now() + OPERATION_TIMEOUT,
                    entry.check_visibility(check),
                )
                .await;
                if let Err(error) = result {
                    self.record_entry_failure(session, &entry, error);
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
        let files = entry.files_cancel();
        let watch_files = !files.is_cancelled();
        let retired = entry.retired();
        let opening = bounded(
            session,
            &entry.cancel,
            entry.deadline().min(Instant::now() + OPERATION_TIMEOUT),
            async {
                let permit = self.authority(session, entry.key.source).await?;
                match send_paste_rpc(
                    session,
                    &permit,
                    &Request::BeginPaste {
                        entry: entry.key.version,
                    },
                )
                .await?
                {
                    Reply::PasteLease {
                        paste_id,
                        expires_ms,
                    } => Ok((permit, paste_id, expires_ms)),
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
        let (permit, paste_id, mut expires_ms) = match outcome {
            Ok(value) => value,
            Err(error) => {
                clipboard::warn_file_failure!(
                    "begin_paste",
                    clipboard_error = error.to_string().as_str()
                );
                self.record_entry_failure(session, &entry, error);
                let _ = reply.send(Err(error));
                return;
            }
        };
        lease.commit(paste_id.clone(), Some(Duration::from_millis(expires_ms)));
        entry.set_paste(lease.clone());
        if reply.send(Ok(())).is_err() {
            let _ = tokio::time::timeout(
                OPERATION_TIMEOUT,
                send_paste_rpc(session, &permit, &Request::EndPaste { paste_id }),
            )
            .await;
            return;
        }

        // Tokenized lease: no persistent control stream is held open.
        // Periodically renew with short RPCs; transient transport drops do not
        // kill the paste unless the lease expires without renewal or is rejected.
        let mut clean_end = false;
        let mut notify_source_end = false;

        loop {
            let renew_interval =
                Duration::from_secs(20).min(Duration::from_millis((expires_ms / 2).max(100)));
            enum Wake {
                Stop,
                Ended,
                Renew,
            }
            let wake = tokio::select! {
                biased;
                _ = session.cancel.cancelled() => Wake::Stop,
                _ = revoke.cancelled() => Wake::Stop,
                _ = files.cancelled(), if watch_files => Wake::Stop,
                _ = retired.cancelled() => Wake::Stop,
                _ = lease.ended.cancelled() => Wake::Ended,
                _ = lease.activity().expired() => Wake::Stop,
                _ = tokio::time::sleep(renew_interval) => Wake::Renew,
            };
            match wake {
                Wake::Stop => {
                    notify_source_end = true;
                    break;
                }
                Wake::Ended => {
                    clean_end = !lease.aborted.is_cancelled();
                    notify_source_end = true;
                    break;
                }
                Wake::Renew => {
                    let renew_deadline = Instant::now() + OPERATION_TIMEOUT;
                    let renew_request = Request::RenewPaste {
                        paste_id: paste_id.clone(),
                    };
                    let renew = tokio::select! {
                        biased;
                        _ = session.cancel.cancelled() => Err(ClipboardError::Stopped),
                        _ = revoke.cancelled() => Err(ClipboardError::Denied),
                        _ = files.cancelled(), if watch_files => Err(ClipboardError::FilesDenied),
                        _ = retired.cancelled() => Err(ClipboardError::Gone),
                        _ = lease.ended.cancelled() => {
                            clean_end = !lease.aborted.is_cancelled();
                            notify_source_end = true;
                            break;
                        }
                        _ = lease.activity().expired() => break,
                        result = tokio::time::timeout_at(
                            renew_deadline.into(),
                            send_paste_rpc(session, &permit, &renew_request),
                        ) => result.unwrap_or(Err(ClipboardError::Transport)),
                    };
                    match renew {
                        Ok(Reply::PasteLease {
                            expires_ms: next_ms,
                            ..
                        }) => {
                            expires_ms = next_ms.max(1);
                            if lease
                                .activity()
                                .renew(Duration::from_millis(expires_ms))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(Reply::Unavailable { reason }) => {
                            if reason != ClipboardError::Transport {
                                if reason == ClipboardError::Denied {
                                    self.record_entry_failure(session, &entry, reason);
                                }
                                break;
                            }
                        }
                        Err(ClipboardError::Transport) => {
                            // Transient network cut or path switch: keep waiting within
                            // the confirmed lease window until reconnect succeeds.
                            let retry_delay = Duration::from_secs(2)
                                .min(Duration::from_millis((expires_ms / 4).max(50)));
                            tokio::select! {
                                biased;
                                _ = session.cancel.cancelled() => break,
                                _ = revoke.cancelled() => break,
                                _ = files.cancelled(), if watch_files => break,
                                _ = retired.cancelled() => break,
                                _ = lease.ended.cancelled() => {
                                    clean_end = !lease.aborted.is_cancelled();
                                    notify_source_end = true;
                                    break;
                                }
                                _ = lease.activity().expired() => break,
                                _ = tokio::time::sleep(retry_delay) => {}
                            }
                        }
                        _ => break,
                    }
                }
            }
        }

        if clean_end {
            abort_on_exit.disarm();
        } else {
            drop(abort_on_exit);
        }
        if notify_source_end {
            let _ = tokio::time::timeout(
                OPERATION_TIMEOUT,
                send_paste_rpc(session, &permit, &Request::EndPaste { paste_id }),
            )
            .await;
        }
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
        let budget = self.channel_budget();
        let service = MemberService::ClipboardFileChannel;
        let active_transport = SyncMutex::new(None);
        let bind = |peer: EndpointId, transport: ServiceTransport| {
            access.check()?;
            if transport.remote_id() != peer {
                return Err(ClipboardError::Denied);
            }
            *active_transport.lock().unwrap() = Some(transport.clone());
            Ok(ClipboardCarrier(transport))
        };
        let opened = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => Err(ClipboardError::Stopped),
            _ = cancel.cancelled() => return,
            error = access.interrupted() => Err(error),
            result = tokio::time::timeout(OPERATION_TIMEOUT, async {
                access.check()?;
                let permit = self.authority(session, access.entry.key.source).await?;
                let peer = EndpointId::from_bytes(permit.peer.as_bytes())
                    .map_err(|_| ClipboardError::Denied)?;
                let contact = session.resources
                    .dial_service(EndpointAddr::new(peer), service)
                    .await
                    .map_err(map_channel_error)?;
                let (transport, stream, request) = contact.channel(service, None)
                    .await
                    .map_err(map_channel_error)?;
                Ok((peer, (bind(peer, transport)?, stream, request)))
            }) => result.unwrap_or(Err(ClipboardError::Transport)),
        };

        let (peer, first) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                clipboard::warn_file_failure!(
                    "stream_file",
                    variant = stage,
                    clipboard_error = error.to_string().as_str(),
                    index = index,
                    size = expected_size,
                    total = received
                );
                self.record_entry_failure(session, &access.entry, error);
                access.fail(error);
                return;
            }
        };

        let channel = Arc::new(BusinessChannel::file_transfer(budget));
        let (mut writer, mut reader) = BusinessChannel::direct_io(channel.clone());
        let driver = channel.run_direct(channel.carry_with_recovery(
            first,
            |stream, request, at| {
                let open = ClipboardFileOpen {
                    channel: request,
                    entry: access.entry.key.version,
                    paste_id: access.paste_id.clone(),
                    index,
                    offset: 0,
                };
                let deadline =
                    at.unwrap_or_else(|| n0_future::time::Instant::now() + OPERATION_TIMEOUT);
                async move { stream.open_clipboard_file(&open, Some(deadline)).await }
            },
            |at, previous| {
                let access = &access;
                async move {
                    access.check()?;
                    #[cfg(test)]
                    {
                        let gate = self.test_recovery_gate.lock().unwrap().take();
                        if let Some((entered, release)) = gate {
                            let _ = entered.send(());
                            release
                                .await
                                .map_err(|_| io::Error::from(io::ErrorKind::ConnectionAborted))??;
                        }
                    }
                    let (transport, stream, request) = session
                        .resources
                        .reconnect_channel(EndpointAddr::new(peer), service, at, &previous)
                        .await?;
                    Ok((bind(peer, transport)?, stream, request))
                }
            },
        ));

        let mut paste_stream = None;
        let mut cancelled_by_caller = false;
        let final_result = {
            let reader_future = async {
                let size = match read_channel_frame::<Reply>(&mut reader).await? {
                    Reply::FileStream { size } => size,
                    Reply::Unavailable { reason } => {
                        let _ = tokio::time::timeout(OPERATION_TIMEOUT, reader.read_ready(1)).await;
                        let _ = writer.finish();
                        return Err(reason);
                    }
                    _ => return Err(ClipboardError::Protocol),
                };
                if size != expected_size {
                    return Err(ClipboardError::Protocol);
                }
                let paste_stream = paste_stream.insert(ActivePasteStream::start(self));
                stage = "body";
                while received < size {
                    access.check()?;
                    let chunk = reader
                        .read_ready(CLIPBOARD_FILE_CHUNK_BYTES)
                        .await
                        .map_err(|_| ClipboardError::Transport)?
                        .ok_or(ClipboardError::Transport)?;
                    if chunk.is_empty() || chunk.len() as u64 > size - received {
                        return Err(ClipboardError::Protocol);
                    }
                    let len = chunk.len() as u64;
                    received += len;
                    access.activity.record(index, received, false)?;
                    paste_stream.record(len);
                    access.check()?;
                    chunks
                        .send(FileChunk::Data(chunk))
                        .await
                        .map_err(|_| ClipboardError::Stopped)?;
                }
                stage = "end";
                match reader
                    .read_ready(1)
                    .await
                    .map_err(|_| ClipboardError::Transport)?
                {
                    None => {}
                    Some(_) => return Err(ClipboardError::Protocol),
                }
                access.check()?;
                chunks
                    .send(FileChunk::Eof)
                    .await
                    .map_err(|_| ClipboardError::Stopped)?;
                stage = "verify";
                // A clean server FIN alone is not a successful application read.
                verified
                    .await
                    .map_err(|_| access.check().err().unwrap_or(ClipboardError::Stopped))?;
                access.check()?;
                access.activity.record(index, size, true)?;
                write_channel_frame(&mut writer, &FileReceipt::Verified).await?;
                writer.finish().map_err(|_| ClipboardError::Transport)?;
                Ok(())
            };

            let driver_error = |error| {
                active_transport
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(ServiceTransport::peer_stop)
                    .and_then(clipboard_stop_error)
                    .unwrap_or_else(|| map_channel_error(error))
            };
            tokio::pin!(driver, reader_future);
            let transfer = async {
                tokio::select! {
                    biased;
                    result = &mut reader_future => {
                        result?;
                        driver.as_mut().await.map_err(driver_error)
                    }
                    result = &mut driver => match result {
                        Ok(()) => reader_future.as_mut().await,
                        Err(error) if error.is::<RecoveryExpired>() => {
                            // Explorer checks access before consuming queued chunks.
                            // Drain both the channel and host queue before failing it.
                            let result = reader_future.as_mut().await;
                            if result == Err(ClipboardError::Transport) {
                                let _ = chunks.reserve_many(chunks.max_capacity()).await;
                            }
                            result.and(Err(ClipboardError::Transport))
                        }
                        Err(error) => Err(driver_error(error)),
                    },
                }
            };
            let result = clipboard::await_paste(transfer, async {
                tokio::select! {
                    biased;
                    _ = session.cancel.cancelled() => ClipboardError::Stopped,
                    _ = cancel.cancelled() => {
                        cancelled_by_caller = true;
                        ClipboardError::Stopped
                    }
                    error = access.interrupted() => error,
                }
            })
            .await;
            if let Err(error) = result
                && let Some(transport) = active_transport.lock().unwrap().as_ref()
            {
                transport.abort(clipboard_stop_code(error), b"clipboard file aborted");
            }
            result
        };
        drop(paste_stream);
        if cancelled_by_caller {
            return;
        }

        match final_result {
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
                // Retire denied entries before failing access so callers observe
                // the cleared clipboard immediately upon receiving Denied.
                self.record_entry_failure(session, &access.entry, error);
                access.fail(error);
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
            .export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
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

        grant_service(&source, &target, Service::Clipboard).await;
        grant_service(&target, &source, Service::Clipboard).await;
        let source_host = enable_with_test_host(&source).await;
        let target_host = enable_with_test_host(&target).await;

        // Both directions need the peer's signed grant and declaration.
        source.sync_services(target.address()).await.unwrap();
        target.sync_services(source.address()).await.unwrap();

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

    async fn grant_service(source: &NativeClient, peer: &NativeClient, service: Service) {
        let previous = source.service_rule_status(service).await.unwrap().revision;
        source
            .set_service_rule(
                source.status().await.node.node_id,
                service,
                previous,
                service_policy::ServiceRule {
                    allowed: [peer.status().await.node.node_id].into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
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
    async fn allow_images_toggle_filters_outbound_and_inbound_png_while_keeping_plain_text() {
        let pair = start_pair().await;
        assert!(pair.source.clipboard_allow_images());
        assert!(pair.target.clipboard_allow_images());

        // Minimal valid 1x1 transparent PNG (IHDR + IDAT + IEND with valid CRCs).
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];

        // 1. Disable outbound image sync on source: mixed text+PNG publishes only PlainUtf8.
        pair.source.set_clipboard_allow_images(false);
        assert!(!pair.source.clipboard_allow_images());
        pair.source_host.set_local(vec![
            (Format::PlainUtf8, b"text-stays".to_vec()),
            (Format::ImagePng, png.clone()),
        ]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (installed, formats) = pair.target_host.installed_entry().unwrap();
        assert_eq!(formats, vec![Format::PlainUtf8]);
        let rendered_text = pair
            .target_host
            .render_format(installed, Format::PlainUtf8, false)
            .await
            .unwrap();
        assert_eq!(rendered_text, b"text-stays");

        // Pure PNG copy on source while allow_images=false does not install on target.
        let installed_before = read_status(&pair.target).await.installed;
        pair.source_host
            .set_local(vec![(Format::ImagePng, png.clone())]);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(read_status(&pair.target).await.installed, installed_before);

        // 2. Re-enable outbound on source, disable inbound on target: PNG is skipped inbound,
        //    while mixed text+PNG still installs PlainUtf8 on target.
        pair.source.set_clipboard_allow_images(true);
        pair.target.set_clipboard_allow_images(false);
        assert!(pair.source.clipboard_allow_images());
        assert!(!pair.target.clipboard_allow_images());

        pair.source_host.set_local(vec![
            (Format::PlainUtf8, b"inbound-text-only".to_vec()),
            (Format::ImagePng, png.clone()),
        ]);
        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed > installed_before
        })
        .await;
        let (installed, formats) = pair.target_host.installed_entry().unwrap();
        assert_eq!(formats, vec![Format::PlainUtf8]);
        assert_eq!(
            pair.target_host
                .render_format(installed, Format::PlainUtf8, false)
                .await
                .unwrap(),
            b"inbound-text-only"
        );

        // 3. Re-enable inbound on target: PNG syncs end-to-end again.
        let installed_before_png = read_status(&pair.target).await.installed;
        pair.target.set_clipboard_allow_images(true);
        pair.source_host
            .set_local(vec![(Format::ImagePng, png.clone())]);
        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed > installed_before_png
        })
        .await;
        let (installed, formats) = pair.target_host.installed_entry().unwrap();
        assert_eq!(formats, vec![Format::ImagePng]);
        assert_eq!(
            pair.target_host
                .render_format(installed, Format::ImagePng, false)
                .await
                .unwrap(),
            png
        );

        pair.source.close().await.unwrap();
        pair.target.close().await.unwrap();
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
        grant_service(&pair.source, &pair.target, Service::Files).await;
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
        grant_service(&pair.source, &pair.target, Service::Files).await;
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

        // Isolate the service switch from the ACL: a granted peer still cannot
        // stream file bytes while the source's Files service is disabled.
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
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
                    .paste_leases
                    .is_empty()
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

    #[tokio::test]
    async fn paste_lease_renews_sliding_ttl_and_stops_immediately_on_revoke() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        // Use a short lease TTL to verify tokenized sliding renewal without a held stream.
        *pair
            .source
            .runtime()
            .clipboard
            .test_paste_lease_ttl
            .lock()
            .unwrap() = Some(Duration::from_millis(450));

        let payload_dir = tempfile::tempdir().unwrap();
        let file_path = payload_dir.path().join("lease-test.bin");
        let file_bytes: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file_path, &file_bytes).unwrap();
        pair.source_host.set_local_files(vec![file_path]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (file_entry, _) = pair.target_host.installed_entry().unwrap();
        let (lease, paste_guard) = pair
            .target_host
            .start_paste(file_entry.clone())
            .await
            .unwrap();
        let paste_id = lease.id().expect("tokenized paste lease id issued");
        assert!(
            pair.source
                .runtime()
                .clipboard
                .state
                .lock()
                .unwrap()
                .paste_leases
                .contains_key(&paste_id)
        );

        // Overwrite source clipboard with new text AND new files, and expire the original
        // entry TTL, then wait past the initial 450ms lease TTL to verify sliding renewal
        // keeps the committed paste lease alive.
        pair.source_host
            .set_local(vec![(Format::PlainUtf8, b"replaced".to_vec())]);
        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 2
        })
        .await;
        let replacement_path = payload_dir.path().join("replacement.bin");
        std::fs::write(&replacement_path, b"new-clipboard-file").unwrap();
        pair.source_host.set_local_files(vec![replacement_path]);
        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 3
        })
        .await;
        file_entry.shorten_deadline(Instant::now());
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(
            pair.source
                .runtime()
                .clipboard
                .state
                .lock()
                .unwrap()
                .paste_leases
                .contains_key(&paste_id),
            "sliding renewal should keep lease alive past initial TTL"
        );
        let received = read_file_stream(
            &pair.target_host,
            file_entry.clone(),
            0,
            file_bytes.len() as u64,
        )
        .await
        .unwrap();
        assert_eq!(received, file_bytes);

        // Revoking Clipboard immediately invalidates the lease on both sides.
        deny_service_for_target(&pair.source, &pair.target, Service::Clipboard).await;
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();
        wait_until(Duration::from_secs(5), || async {
            pair.source
                .runtime()
                .clipboard
                .state
                .lock()
                .unwrap()
                .paste_leases
                .is_empty()
                && file_entry.start_file(Some(&lease)).is_err()
        })
        .await;
        assert_eq!(
            file_entry.start_file(Some(&lease)).err(),
            Some(ClipboardError::Denied)
        );

        drop(paste_guard);
        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[test]
    fn file_channel_replacement_must_name_the_original_paste_and_file_range() {
        let origin = crate::forwarding::ChannelOrigin {
            connection: [7; 32],
            stream: 3,
        };
        let request = crate::forwarding::ChannelRequest {
            origin: origin.clone(),
            id: "0123456789abcdef0123456789abcdef".into(),
            resume: false,
            generation: 0,
        };
        let (slot, _incoming) = ReplacementSlot::open(origin, &request).unwrap();
        let resume = ClipboardFileOpen {
            channel: request.next_attempt().unwrap(),
            entry: EntryVersion {
                instance: 1,
                generation: 2,
            },
            paste_id: Some("paste".into()),
            index: 3,
            offset: 4,
        };
        let mut active = ActiveFileChannel {
            slot,
            entry: resume.entry,
            paste_id: resume.paste_id.clone(),
            index: resume.index,
            offset: resume.offset,
            abort: CancellationToken::new(),
            active_transport: Arc::new(SyncMutex::new(None)),
        };
        let mut other_entry = resume.clone();
        other_entry.entry.generation += 1;
        let mut other_paste = resume.clone();
        other_paste.paste_id = None;
        let mut other_file = resume.clone();
        other_file.index += 1;
        let mut other_range = resume.clone();
        other_range.offset += 1;
        for other in [other_entry, other_paste, other_file, other_range] {
            assert!(matches!(
                active.reserve(&other),
                Err(ChannelReady::Rejected)
            ));
        }
        assert!(active.reserve(&resume).is_ok());
    }

    fn lose_next_ready(pair: &PairedClipboard) -> tokio::sync::oneshot::Receiver<ActiveTransport> {
        let (lost, observed) = tokio::sync::oneshot::channel();
        pair.source
            .runtime()
            .clipboard
            .test_lost_ready
            .lock()
            .unwrap()
            .push_back(lost);
        observed
    }

    fn interrupt_paste(pair: &PairedClipboard) -> ActiveTransport {
        let runtime = pair.source.runtime();
        let active = runtime.clipboard.file_channels.lock().unwrap();
        assert_eq!(active.len(), 1);
        let owner = active.values().next().unwrap().active_transport.clone();
        owner
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .abort(REPLACE_CARRIER, b"test paste carrier drop");
        owner
    }

    #[tokio::test]
    async fn committed_paste_survives_slow_verification_and_full_prefetch() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(inbox.path().to_owned())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let short = dir.path().join("short");
        let large = dir.path().join("large");
        let bytes = vec![0x5a; 20 * CLIPBOARD_FILE_CHUNK_BYTES];
        std::fs::write(&short, b"AB").unwrap();
        std::fs::write(&large, &bytes).unwrap();
        pair.source_host.set_local_files(vec![short, large]);
        wait_until(OPERATION_TIMEOUT, || async {
            pair.target_host.installed_entry().is_some()
        })
        .await;
        let host = &pair.target_host;
        let (entry, _) = host.installed_entry().unwrap();
        let manifest = host
            .render_format(entry.clone(), Format::FileSelection, true)
            .await
            .unwrap();
        let manifest = FileSelectionManifest::from_wire(&manifest).unwrap();
        let index = |name: &str| {
            manifest
                .entries
                .iter()
                .position(|e| e.path == name)
                .unwrap() as u32
        };
        let (lease, _guard) = host.start_paste(entry.clone()).await.unwrap();
        let (mut small, ack, cancel, access) = host
            .open_file_stream(entry.clone(), index("short"), 2)
            .await
            .unwrap();
        let (mut full, large_ack, large_cancel, large_access) = host
            .open_file_stream(entry, index("large"), bytes.len() as u64)
            .await
            .unwrap();
        let mut tail = match small.recv().await.unwrap() {
            FileChunk::Data(chunk) => chunk.into_iter(),
            FileChunk::Eof => panic!("missing body"),
        };
        assert_eq!(tail.next(), Some(b'A'));
        wait_until(OPERATION_TIMEOUT, || async {
            full.capacity() == 0 && !small.is_empty()
        })
        .await;
        // Real two-node channels: do not advance QUIC timers or fake renewals.
        tokio::time::sleep(Duration::from_secs(76)).await;
        assert!(lease.activity().live());
        access.check().unwrap();
        let mut remaining = tail.collect::<Vec<_>>();
        while let FileChunk::Data(chunk) = small.recv().await.unwrap() {
            remaining.extend(chunk);
        }
        assert_eq!(remaining, b"B");
        ack.send(()).unwrap();
        cancel.disarm();

        let mut received = Vec::new();
        while let FileChunk::Data(chunk) = full.recv().await.unwrap() {
            large_access.check().unwrap();
            received.extend(chunk);
        }
        assert_eq!(received, bytes);
        large_ack.send(()).unwrap();
        large_cancel.disarm();
        wait_until(OPERATION_TIMEOUT, || async {
            read_status(&pair.source).await.served == 2
                && read_status(&pair.target).await.rendered == 2
        })
        .await;
        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_file_channel_recovers_across_carrier_drop_and_reports_live_rate() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(inbox.path().to_path_buf())
            .await
            .unwrap();
        let target_inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.target, &pair.source, Service::Files).await;
        pair.target
            .enable_files(target_inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        let payload_dir = tempfile::tempdir().unwrap();
        let file_path = payload_dir.path().join("recover-16m.bin");
        let file_bytes: Vec<u8> = (0..(16 * 1024 * 1024))
            .map(|i| ((i * 29 + 7) % 253) as u8)
            .collect();
        std::fs::write(&file_path, &file_bytes).unwrap();
        pair.source_host.set_local_files(vec![file_path]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (file_entry, _) = pair.target_host.installed_entry().unwrap();
        let (_lease, _paste_guard) = pair
            .target_host
            .start_paste(file_entry.clone())
            .await
            .unwrap();

        let mut first_loss = lose_next_ready(&pair);
        let mut replay_loss = lose_next_ready(&pair);
        let (mut rx, ack, cancel, access) = pair
            .target_host
            .open_file_stream(file_entry.clone(), 0, file_bytes.len() as u64)
            .await
            .unwrap();

        let mut received = Vec::with_capacity(file_bytes.len());
        let first = tokio::time::timeout(OPERATION_TIMEOUT, rx.recv())
            .await
            .expect("lost Ready must replay promptly")
            .expect("first file chunk");
        let owner = first_loss.try_recv().unwrap();
        assert!(Arc::ptr_eq(&owner, &replay_loss.try_recv().unwrap()));
        match first {
            FileChunk::Data(chunk) => received.extend_from_slice(&chunk),
            FileChunk::Eof => panic!("unexpected early EOF"),
        }
        // Live paste rate is populated while streaming.
        let during = pair.target.runtime().clipboard.status();
        assert!(during.paste_active);
        assert!(during.paste_rate_bytes_per_sec > 0);
        assert!(
            received.len() < file_bytes.len() / 2,
            "carrier drop must occur mid-transfer, received {} of {}",
            received.len(),
            file_bytes.len()
        );

        // A second cut must hit the replacement, not buffered data from the
        // old pair. Half the file exceeds the host queue plus channel read-ahead.
        let mut replacement_loss = lose_next_ready(&pair);
        assert!(Arc::ptr_eq(&owner, &interrupt_paste(&pair)));
        while received.len() < file_bytes.len() / 2 {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv())
                .await
                .unwrap()
            {
                Some(FileChunk::Data(chunk)) => received.extend_from_slice(&chunk),
                _ => panic!("replacement stopped before halfway: {:?}", access.check()),
            }
        }
        assert!(Arc::ptr_eq(&owner, &replacement_loss.try_recv().unwrap()));
        assert!(Arc::ptr_eq(&owner, &interrupt_paste(&pair)));

        // Remaining bytes recover transparently via BusinessChannel without losing a byte.
        loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv())
                .await
                .expect("recovered chunk before timeout")
            {
                Some(FileChunk::Data(chunk)) => received.extend_from_slice(&chunk),
                Some(FileChunk::Eof) => {
                    assert_eq!(received.len(), file_bytes.len());
                    assert_eq!(received, file_bytes);
                    ack.send(()).unwrap();
                    cancel.disarm();
                    break;
                }
                None => panic!("stream failed instead of recovering: {:?}", access.check()),
            }
        }

        wait_until(Duration::from_secs(5), || async {
            let target_status = read_status(&pair.target).await;
            let source_status = read_status(&pair.source).await;
            target_status.rendered == 1
                && source_status.served == 1
                && !target_status.paste_active
                && target_status.paste_rate_bytes_per_sec == 0
        })
        .await;
        let final_target = read_status(&pair.target).await;
        assert_eq!(final_target.failed, 0);
        assert!(!final_target.paste_active);
        assert_eq!(final_target.paste_rate_bytes_per_sec, 0);

        // Clipboard file streaming never pollutes the File Transfer task list.
        assert!(pair.target.file_tasks().is_empty());
        assert!(pair.source.file_tasks().is_empty());

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_file_channel_recovery_expiry_errors_cleanly_without_polluting_files() {
        check_failed_redial(ClipboardError::Transport).await;
    }

    #[tokio::test]
    async fn clipboard_file_channel_denied_redial_stops_without_waiting_for_lease_expiry() {
        check_failed_redial(ClipboardError::Denied).await;
    }

    async fn check_failed_redial(expected: ClipboardError) {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(inbox.path().to_path_buf())
            .await
            .unwrap();
        let target_inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.target, &pair.source, Service::Files).await;
        pair.target
            .enable_files(target_inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        let payload_dir = tempfile::tempdir().unwrap();
        let file_path = payload_dir.path().join("expire-16m.bin");
        let file_bytes: Vec<u8> = (0..(16 * 1024 * 1024))
            .map(|i| ((i * 13 + 5) % 247) as u8)
            .collect();
        std::fs::write(&file_path, &file_bytes).unwrap();
        pair.source_host.set_local_files(vec![file_path]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (file_entry, _) = pair.target_host.installed_entry().unwrap();
        let (_lease, _paste_guard) = pair
            .target_host
            .start_paste(file_entry.clone())
            .await
            .unwrap();
        let target = pair.target.runtime();
        if expected == ClipboardError::Transport {
            // Use a real deadline, without advancing QUIC or lease time.
            *target.clipboard.channel_budget.lock().unwrap() =
                ChannelContext::new(crate::forwarding::ChannelPolicy { recovery_ms: 250 }).unwrap();
        }
        let budget = target.clipboard.channel_budget();
        let (mut rx, _ack, _cancel, access) = pair
            .target_host
            .open_file_stream(file_entry.clone(), 0, file_bytes.len() as u64)
            .await
            .unwrap();

        let Some(FileChunk::Data(mut received)) = rx.recv().await else {
            panic!("expected initial chunk before disconnect");
        };
        // Block the host queue until there are accepted, unread channel bytes.
        let buffered = || budget.status()["file_receive_bytes"].as_u64().unwrap();
        wait_until(OPERATION_TIMEOUT, || async {
            rx.capacity() == 0 && buffered() == CLIPBOARD_FILE_CHUNK_BYTES as u64
        })
        .await;
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (mut release, reconnect) = tokio::sync::oneshot::channel();
        *target.clipboard.test_recovery_gate.lock().unwrap() = Some((entered, reconnect));
        let started = Instant::now();
        interrupt_paste(&pair);
        tokio::time::timeout(OPERATION_TIMEOUT, waiting)
            .await
            .unwrap()
            .unwrap();
        let accepted = target.clipboard.status().body_bytes + buffered();
        assert!(buffered() > 0);
        if expected == ClipboardError::Denied {
            assert_eq!(budget.policy.recovery_ms, 60_000);
            release
                .send(Err(io::ErrorKind::PermissionDenied.into()))
                .unwrap();
            wait_until(Duration::from_secs(2), || async { access.check().is_err() }).await;
            assert_eq!(access.check(), Err(ClipboardError::Denied));
        } else {
            tokio::time::timeout(Duration::from_secs(2), release.closed())
                .await
                .unwrap();
            assert!(started.elapsed() >= Duration::from_millis(budget.policy.recovery_ms));
            assert_eq!(
                access.check(),
                Ok(()),
                "accepted bytes must remain readable"
            );
        }

        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("failed redial must terminate the stream")
        {
            match chunk {
                FileChunk::Data(chunk) => {
                    if expected == ClipboardError::Transport {
                        assert_eq!(access.check(), Ok(()), "queued bytes must remain readable");
                    }
                    received.extend_from_slice(&chunk);
                }
                FileChunk::Eof => panic!("interruption must not forge EOF"),
            }
        }
        if expected == ClipboardError::Transport {
            assert_eq!(received.len() as u64, accepted);
        }
        assert_eq!(received, file_bytes[..received.len()]);
        assert_eq!(access.check(), Err(expected));
        drop(target);

        wait_until(Duration::from_secs(5), || async {
            let status = read_status(&pair.target).await;
            status.failed >= 1 && !status.paste_active && status.paste_rate_bytes_per_sec == 0
        })
        .await;

        // Service toggles remain enabled and File Transfer task list stays empty.
        let clipboard_status = read_status(&pair.target).await;
        assert!(clipboard_status.enabled);
        assert!(!clipboard_status.paste_active);
        assert_eq!(clipboard_status.paste_rate_bytes_per_sec, 0);
        assert!(pair.target.files_enabled());
        assert!(pair.target.file_tasks().is_empty());
        assert!(pair.source.files_enabled());
        assert!(pair.source.file_tasks().is_empty());

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_file_channel_aborts_immediately_on_revocation_or_explicit_cancel() {
        for revoked_service in [Some(Service::Files), Some(Service::Clipboard), None] {
            let pair = start_pair().await;
            let inbox = tempfile::tempdir().unwrap();
            grant_service(&pair.source, &pair.target, Service::Files).await;
            pair.source
                .enable_files(inbox.path().to_path_buf())
                .await
                .unwrap();
            let target_inbox = tempfile::tempdir().unwrap();
            grant_service(&pair.target, &pair.source, Service::Files).await;
            pair.target
                .enable_files(target_inbox.path().to_path_buf())
                .await
                .unwrap();
            pair.target
                .sync_services(pair.source.address())
                .await
                .unwrap();

            // Use the default 60s recovery window to prove revocation aborts immediately
            // rather than waiting out the 60s recovery window.
            let payload_dir = tempfile::tempdir().unwrap();
            let file_path = payload_dir.path().join("revoke-16m.bin");
            let file_bytes: Vec<u8> = (0..(16 * 1024 * 1024))
                .map(|i| ((i * 19 + 3) % 241) as u8)
                .collect();
            std::fs::write(&file_path, &file_bytes).unwrap();
            pair.source_host.set_local_files(vec![file_path]);

            wait_until(Duration::from_secs(10), || async {
                read_status(&pair.target).await.installed >= 1
            })
            .await;
            let (file_entry, _) = pair.target_host.installed_entry().unwrap();
            let (_lease, _paste_guard) = pair
                .target_host
                .start_paste(file_entry.clone())
                .await
                .unwrap();
            let (mut rx, _ack, cancel, access) = pair
                .target_host
                .open_file_stream(file_entry.clone(), 0, file_bytes.len() as u64)
                .await
                .unwrap();

            let first = rx.recv().await.expect("initial chunk before revoke");
            assert!(matches!(first, FileChunk::Data(_)));

            let revoked_at = Instant::now();
            if let Some(service) = revoked_service {
                deny_service_for_target(&pair.source, &pair.target, service).await;
            } else {
                // Dropping the host guard explicitly cancels this read, not the lease.
                drop(cancel);
            }

            let mut saw_eof = false;
            while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("revoked channel must terminate promptly")
            {
                if matches!(chunk, FileChunk::Eof) {
                    saw_eof = true;
                }
            }
            assert!(!saw_eof);
            assert!(
                revoked_at.elapsed() < Duration::from_secs(2),
                "mid-stream {:?} revocation took {:?} (must not wait for 60s recovery window)",
                revoked_service,
                revoked_at.elapsed()
            );
            if let Some(service) = revoked_service {
                let err = access.check().expect_err("revoked stream must carry error");
                assert!(
                    matches!(err, ClipboardError::Denied | ClipboardError::FilesDenied),
                    "expected Denied/FilesDenied on {service:?} revocation, got {err:?}"
                );
            } else {
                wait_until(Duration::from_secs(2), || async {
                    pair.source
                        .runtime()
                        .clipboard
                        .file_channels
                        .lock()
                        .unwrap()
                        .is_empty()
                })
                .await;
                assert_eq!(read_status(&pair.source).await.served, 0);
                assert_eq!(read_status(&pair.target).await.rendered, 0);
            }
            assert!(pair.target.file_tasks().is_empty());
            assert!(pair.source.file_tasks().is_empty());

            pair.target.close().await.unwrap();
            pair.source.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn stale_access_snapshot_cannot_recreate_revoked_permit_or_overwrite_latest_access() {
        let pair = start_pair().await;
        {
            let source_runtime = pair.source.runtime();
            let relay = &source_runtime.clipboard;
            let session = relay.session().unwrap();
            let peer = VerifyingKey::from_bytes(pair.target.address().id.as_bytes()).unwrap();

            let stale_access = relay.current_access(&session).await.unwrap();
            assert!(relay.permitted(stale_access.clone(), peer).is_ok());

            deny_service_for_target(&pair.source, &pair.target, Service::Clipboard).await;
            assert!(!relay.state.lock().unwrap().permits.contains_key(&peer));

            // A stale pre-revocation snapshot must not recreate a revoked PeerPermit.
            assert!(matches!(
                relay.permitted(stale_access.clone(), peer),
                Err(ClipboardError::Denied)
            ));
            assert!(!relay.state.lock().unwrap().permits.contains_key(&peer));

            // Caching an older snapshot must not regress state.access.
            let latest_len = relay
                .state
                .lock()
                .unwrap()
                .access
                .as_ref()
                .unwrap()
                .ledger
                .records()
                .len();
            assert!(latest_len > stale_access.ledger.records().len());
            let cached = NativeClipboard::cache_latest_access(
                &mut relay.state.lock().unwrap(),
                stale_access.clone(),
            );
            assert_eq!(cached.ledger.records().len(), latest_len);
            assert_eq!(
                relay
                    .state
                    .lock()
                    .unwrap()
                    .access
                    .as_ref()
                    .unwrap()
                    .ledger
                    .records()
                    .len(),
                latest_len
            );
        }

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn expired_unpruned_paste_lease_cannot_be_resurrected_by_new_channel() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        let payload_dir = tempfile::tempdir().unwrap();
        let file_path = payload_dir.path().join("expired-lease.bin");
        let file_bytes = b"cannot resurrect expired lease".to_vec();
        std::fs::write(&file_path, &file_bytes).unwrap();
        pair.source_host.set_local_files(vec![file_path]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (file_entry, _) = pair.target_host.installed_entry().unwrap();
        let (lease, _paste_guard) = pair
            .target_host
            .start_paste(file_entry.clone())
            .await
            .unwrap();
        let paste_id = lease.id().expect("paste lease id");

        // Replace current clipboard selection so only the paste lease could serve the old file.
        pair.source_host
            .set_local(vec![(Format::PlainUtf8, b"replacement".to_vec())]);
        wait_until(Duration::from_secs(5), || async {
            pair.source
                .runtime()
                .clipboard
                .state
                .lock()
                .unwrap()
                .current_files
                .is_none()
        })
        .await;

        // Expire the lease without pruning it yet; no channel is active.
        {
            let source_runtime = pair.source.runtime();
            let mut state = source_runtime.clipboard.state.lock().unwrap();
            let record = state.paste_leases.get_mut(&paste_id).unwrap();
            record.paste.activity.renew(Duration::ZERO).unwrap();
        }

        // Opening a new file channel against the expired lease must fail with Gone
        // rather than resurrecting it.
        let (mut rx, _ack, _cancel, access) = pair
            .target_host
            .open_file_stream(file_entry.clone(), 0, file_bytes.len() as u64)
            .await
            .unwrap();
        let mut saw_eof = false;
        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("expired lease channel must fail promptly")
        {
            if matches!(chunk, FileChunk::Eof) {
                saw_eof = true;
            }
        }
        assert!(!saw_eof);
        assert_eq!(access.check(), Err(ClipboardError::Gone));
        {
            let source_runtime = pair.source.runtime();
            let state = source_runtime.clipboard.state.lock().unwrap();
            assert!(!state.paste_leases.contains_key(&paste_id));
        }

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn begin_paste_reply_failure_rolls_back_lease_slot() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        let payload_dir = tempfile::tempdir().unwrap();
        let file_path = payload_dir.path().join("rollback.bin");
        std::fs::write(&file_path, b"rollback lease slot").unwrap();
        pair.source_host.set_local_files(vec![file_path]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (file_entry, _) = pair.target_host.installed_entry().unwrap();

        // A failed local reply must release its slot before the next request.
        {
            let source_runtime = pair.source.runtime();
            let source_relay = &source_runtime.clipboard;
            let source_session = source_relay.session().unwrap();
            let target_peer =
                VerifyingKey::from_bytes(pair.target.address().id.as_bytes()).unwrap();
            let permit = source_relay
                .authority(&source_session, target_peer)
                .await
                .unwrap();
            {
                let (mut stream, _, _) = DataStream::local(64);
                stream.cancel();
                assert!(
                    source_relay
                        .reply_begin_paste(
                            &source_session,
                            &permit,
                            file_entry.key.version,
                            &mut stream
                        )
                        .await
                        .is_err()
                );
            }
            assert!(source_relay.state.lock().unwrap().paste_leases.is_empty());

            // End-to-end BeginPaste where the peer cancels the stream before the reply finishes,
            // repeated more than MAX_PASTE_LEASES times to prove slots are not leaked.
            let target_runtime = pair.target.runtime();
            let target_relay = &target_runtime.clipboard;
            let target_session = target_relay.session().unwrap();
            let source_peer =
                VerifyingKey::from_bytes(pair.source.address().id.as_bytes()).unwrap();
            let target_permit = target_relay
                .authority(&target_session, source_peer)
                .await
                .unwrap();
            for _ in 0..=MAX_PASTE_LEASES {
                let (connection, mut stream, _) =
                    outgoing(&target_session, &target_permit).await.unwrap();
                send_request(
                    &mut stream,
                    &Request::BeginPaste {
                        entry: file_entry.key.version,
                    },
                )
                .await
                .unwrap();
                stream.cancel();
                connection.end(b"aborted before reply");
            }
            wait_until(Duration::from_secs(5), || async {
                source_relay.state.lock().unwrap().paste_leases.is_empty()
            })
            .await;
        }
        // A legitimate paste lease still succeeds immediately even after MAX_PASTE_LEASES+1 aborted attempts.
        let (_lease, _guard) = pair
            .target_host
            .start_paste(file_entry.clone())
            .await
            .unwrap();

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn check_selection_denied_retires_installed_file_entry() {
        let pair = start_pair().await;
        let inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        let payload_dir = tempfile::tempdir().unwrap();
        let file_path = payload_dir.path().join("check-denied.txt");
        std::fs::write(&file_path, b"revoked selection").unwrap();
        pair.source_host.set_local_files(vec![file_path]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (file_entry, _) = pair.target_host.installed_entry().unwrap();
        assert!(!read_status(&pair.target).await.current_formats.is_empty());

        // A newer selection from the same peer must NOT be retired by a late Denied for the old entry.
        let file_path_2 = payload_dir.path().join("check-denied-2.txt");
        std::fs::write(&file_path_2, b"newer selection").unwrap();
        pair.source_host.set_local_files(vec![file_path_2]);
        wait_until(Duration::from_secs(10), || async {
            pair.target_host
                .installed_entry()
                .is_some_and(|(current, _)| !Arc::ptr_eq(&current, &file_entry))
        })
        .await;
        let (newer_entry, _) = pair.target_host.installed_entry().unwrap();
        {
            let target_runtime = pair.target.runtime();
            let mut state = target_runtime.clipboard.state.lock().unwrap();
            assert!(!NativeClipboard::retire_denied_installed(
                &mut state,
                &file_entry,
                ClipboardError::Denied,
            ));
            assert!(
                state
                    .installed
                    .as_ref()
                    .is_some_and(|installed| Arc::ptr_eq(installed, &newer_entry))
            );
        }

        // Revoke on source without syncing policy to target yet so target still holds newer_entry.
        deny_service_for_target(&pair.source, &pair.target, Service::Clipboard).await;
        assert!(pair.target_host.installed_entry().is_some());

        let err = pair
            .target_host
            .check_selection(newer_entry.clone())
            .await
            .unwrap_err();
        assert_eq!(err, ClipboardError::Denied);
        assert!(pair.target_host.installed_entry().is_none());
        assert!(
            pair.target
                .runtime()
                .clipboard
                .state
                .lock()
                .unwrap()
                .installed
                .is_none()
        );
        assert!(read_status(&pair.target).await.current_formats.is_empty());

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn enforce_access_wakes_refresh_when_peer_becomes_newly_permitted() {
        let pair = start_pair().await;

        // Simulate initial toggle / policy-sync skew: target temporarily denies Clipboard
        // for source so target's startup refresh and source's first announce cannot sync.
        deny_service_for_target(&pair.target, &pair.source, Service::Clipboard).await;
        wait_until(Duration::from_secs(5), || async {
            let source_key = VerifyingKey::from_bytes(pair.source.address().id.as_bytes()).unwrap();
            let runtime = pair.target.runtime();
            let state = runtime.clipboard.state.lock().unwrap();
            state
                .access
                .as_ref()
                .is_some_and(|access| !clipboard::permitted(access, source_key))
        })
        .await;

        // Source copies while target still denies source: announce is rejected/skipped.
        pair.source_host.set_local(vec![(
            Format::PlainUtf8,
            b"first-copy-after-reallow".to_vec(),
        )]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(pair.target_host.installed_entry().is_none());

        // Policy sync lands on target: re-allow source WITHOUT source copying a second time.
        let status = pair.target.service_status().await.unwrap();
        let entry = status["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["service"] == "clipboard")
            .unwrap();
        let mut policy: service_policy::RuleStatus =
            serde_json::from_value(entry["policy"].clone()).unwrap();
        let source_key = VerifyingKey::from_bytes(pair.source.address().id.as_bytes()).unwrap();
        policy.rule.denied.remove(&source_key);
        pair.target
            .set_service_rule(
                policy.provider,
                Service::Clipboard,
                policy.revision,
                policy.rule,
            )
            .await
            .unwrap();

        // Target's enforce_access must wake refresh_current and pull source's existing entry.
        wait_until(Duration::from_secs(3), || async {
            pair.target_host.installed_entry().is_some()
        })
        .await;
        let (installed, _) = pair.target_host.installed_entry().unwrap();
        let rendered = pair
            .target_host
            .render_format(installed, Format::PlainUtf8, false)
            .await
            .unwrap();
        assert_eq!(rendered, b"first-copy-after-reallow");

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn deferred_install_retries_the_same_version_and_ignores_late_failure() {
        let pair = start_pair().await;
        let relay = pair.target.runtime().clipboard.clone();
        let first = pair.target_host.defer_next_install();
        pair.source_host
            .set_local(vec![(Format::PlainUtf8, b"one".to_vec())]);
        let reply = tokio::time::timeout(OPERATION_TIMEOUT, first)
            .await
            .unwrap()
            .unwrap();
        let failures = relay.status().failed;
        assert_eq!(relay.status().installed, 0);
        reply.send(Err(ClipboardError::Unavailable)).unwrap();
        wait_until(OPERATION_TIMEOUT, || async {
            relay.status().failed > failures
        })
        .await;
        assert_eq!(relay.status().installed, 0);
        relay.member_connected(pair.source.address().id).await;
        assert_eq!(relay.status().installed, 1);

        let next = pair.target_host.defer_next_install();
        pair.source_host
            .set_local(vec![(Format::PlainUtf8, b"two".to_vec())]);
        let stale = tokio::time::timeout(OPERATION_TIMEOUT, next)
            .await
            .unwrap()
            .unwrap();
        pair.source_host
            .set_local(vec![(Format::PlainUtf8, b"three".to_vec())]);
        wait_until(OPERATION_TIMEOUT, || async {
            relay.status().installed == 2
        })
        .await;
        let failed = relay.status().failed;
        let _ = stale.send(Err(ClipboardError::Unavailable));
        relay.member_connected(pair.source.address().id).await;
        assert_eq!(relay.status().installed, 2);
        assert_eq!(relay.status().failed, failed);
        let (entry, _) = pair.target_host.installed_entry().unwrap();
        assert_eq!(
            pair.target_host
                .render_format(entry, Format::PlainUtf8, false)
                .await
                .unwrap(),
            b"three"
        );
        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn transient_busy_and_unavailable_install_failures_allow_retry_without_dedup_poisoning() {
        let pair = start_pair().await;

        pair.target_host.fail_next_install(ClipboardError::Busy);
        pair.source_host
            .set_local(vec![(Format::PlainUtf8, b"retry-after-busy".to_vec())]);
        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.target).await.failed >= 1
        })
        .await;
        assert!(pair.target_host.installed_entry().is_none());
        let failed = read_status(&pair.target).await;
        assert_eq!(failed.installed, 0);

        pair.target
            .runtime()
            .clipboard
            .member_connected(pair.source.address().id)
            .await;
        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.target).await.installed == 1
        })
        .await;
        let (installed_v1, _) = pair.target_host.installed_entry().unwrap();
        let rendered_v1 = pair
            .target_host
            .render_format(installed_v1.clone(), Format::PlainUtf8, false)
            .await
            .unwrap();
        assert_eq!(rendered_v1, b"retry-after-busy");

        // Second transient failure (Unavailable) after a successful install must roll
        // back latest to V1 (not poison V2) so retrying V2 succeeds.
        let failed_before = read_status(&pair.target).await.failed;
        pair.target_host
            .fail_next_install(ClipboardError::Unavailable);
        pair.source_host.set_local(vec![(
            Format::PlainUtf8,
            b"retry-after-unavailable".to_vec(),
        )]);
        wait_until(Duration::from_secs(5), || async {
            read_status(&pair.target).await.failed > failed_before
        })
        .await;

        pair.target
            .runtime()
            .clipboard
            .member_connected(pair.source.address().id)
            .await;
        wait_until(Duration::from_secs(5), || async {
            pair.target_host
                .installed_entry()
                .is_some_and(|(entry, _)| !Arc::ptr_eq(&entry, &installed_v1))
        })
        .await;
        let (installed_v2, _) = pair.target_host.installed_entry().unwrap();
        let rendered_v2 = pair
            .target_host
            .render_format(installed_v2, Format::PlainUtf8, false)
            .await
            .unwrap();
        assert_eq!(rendered_v2, b"retry-after-unavailable");

        pair.target.close().await.unwrap();
        pair.source.close().await.unwrap();
    }

    #[tokio::test]
    async fn begin_paste_and_stream_file_denied_retire_installed_file_entry() {
        let pair = start_pair().await;
        let source_inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.source, &pair.target, Service::Files).await;
        pair.source
            .enable_files(source_inbox.path().to_path_buf())
            .await
            .unwrap();
        let target_inbox = tempfile::tempdir().unwrap();
        grant_service(&pair.target, &pair.source, Service::Files).await;
        pair.target
            .enable_files(target_inbox.path().to_path_buf())
            .await
            .unwrap();
        pair.target
            .sync_services(pair.source.address())
            .await
            .unwrap();

        let payload_dir = tempfile::tempdir().unwrap();
        let file_one = payload_dir.path().join("paste-denied-1.txt");
        std::fs::write(&file_one, b"paste-denied-1").unwrap();
        pair.source_host.set_local_files(vec![file_one]);

        wait_until(Duration::from_secs(10), || async {
            read_status(&pair.target).await.installed >= 1
        })
        .await;
        let (entry_one, _) = pair.target_host.installed_entry().unwrap();

        deny_service_for_target(&pair.source, &pair.target, Service::Clipboard).await;
        assert!(matches!(
            pair.target_host.start_paste(entry_one.clone()).await,
            Err(ClipboardError::Denied)
        ));
        assert!(pair.target_host.installed_entry().is_none());
        assert!(
            pair.target
                .runtime()
                .clipboard
                .state
                .lock()
                .unwrap()
                .installed
                .is_none()
        );
        assert!(read_status(&pair.target).await.current_formats.is_empty());

        // Re-allow Clipboard on source, install a fresh file entry, start a paste lease,
        // then deny Clipboard before streaming its body to verify stream_file also retires it.
        let status = pair.source.service_status().await.unwrap();
        let policy_entry = status["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["service"] == "clipboard")
            .unwrap();
        let mut policy: service_policy::RuleStatus =
            serde_json::from_value(policy_entry["policy"].clone()).unwrap();
        let target_key = VerifyingKey::from_bytes(pair.target.address().id.as_bytes()).unwrap();
        policy.rule.denied.remove(&target_key);
        pair.source
            .set_service_rule(
                policy.provider,
                Service::Clipboard,
                policy.revision,
                policy.rule,
            )
            .await
            .unwrap();
        wait_until(Duration::from_secs(5), || async {
            let runtime = pair.source.runtime();
            let state = runtime.clipboard.state.lock().unwrap();
            state
                .access
                .as_ref()
                .is_some_and(|access| clipboard::permitted(access, target_key))
        })
        .await;

        let file_two = payload_dir.path().join("stream-denied-2.txt");
        std::fs::write(&file_two, b"stream-denied-2").unwrap();
        pair.source_host.set_local_files(vec![file_two]);
        wait_until(Duration::from_secs(10), || async {
            pair.target_host.installed_entry().is_some()
        })
        .await;
        let (entry_two, _) = pair.target_host.installed_entry().unwrap();
        let (_lease, _paste_guard) = pair
            .target_host
            .start_paste(entry_two.clone())
            .await
            .unwrap();

        deny_service_for_target(&pair.source, &pair.target, Service::Clipboard).await;
        let err = read_file_stream(&pair.target_host, entry_two, 0, 15)
            .await
            .unwrap_err();
        assert_eq!(err, ClipboardError::Denied);
        assert!(pair.target_host.installed_entry().is_none());
        assert!(
            pair.target
                .runtime()
                .clipboard
                .state
                .lock()
                .unwrap()
                .installed
                .is_none()
        );
        assert!(read_status(&pair.target).await.current_formats.is_empty());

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

fn clipboard_stop_code(error: ClipboardError) -> u32 {
    let offset = match error {
        ClipboardError::Disabled => 0,
        ClipboardError::Denied => 1,
        ClipboardError::FilesDisabled => 2,
        ClipboardError::FilesDenied => 3,
        ClipboardError::Unsupported => 4,
        ClipboardError::Busy => 5,
        ClipboardError::Gone => 6,
        ClipboardError::SourceUnavailable => 7,
        ClipboardError::Unavailable => 8,
        ClipboardError::Read => 9,
        ClipboardError::SnapshotChanged => 10,
        ClipboardError::TooLarge => 11,
        ClipboardError::RepresentationTooLarge => 12,
        ClipboardError::Protocol => 13,
        ClipboardError::Write => 14,
        ClipboardError::Stopped => 15,
        ClipboardError::Transport => 16,
    };
    (CLIPBOARD_STOP_BASE + offset) as u32
}

fn clipboard_stop_error(code: u64) -> Option<ClipboardError> {
    match code.checked_sub(CLIPBOARD_STOP_BASE)? {
        0 => Some(ClipboardError::Disabled),
        1 => Some(ClipboardError::Denied),
        2 => Some(ClipboardError::FilesDisabled),
        3 => Some(ClipboardError::FilesDenied),
        4 => Some(ClipboardError::Unsupported),
        5 => Some(ClipboardError::Busy),
        6 => Some(ClipboardError::Gone),
        7 => Some(ClipboardError::SourceUnavailable),
        8 => Some(ClipboardError::Unavailable),
        9 => Some(ClipboardError::Read),
        10 => Some(ClipboardError::SnapshotChanged),
        11 => Some(ClipboardError::TooLarge),
        12 => Some(ClipboardError::RepresentationTooLarge),
        13 => Some(ClipboardError::Protocol),
        14 => Some(ClipboardError::Write),
        15 => Some(ClipboardError::Stopped),
        16 => Some(ClipboardError::Transport),
        _ => None,
    }
}

fn map_channel_error(error: ChannelFailure) -> ClipboardError {
    if let Some(error) = error.downcast_ref::<ClipboardError>() {
        return *error;
    }
    if error.is::<OpenBusy>() {
        return ClipboardError::Busy;
    }
    if let Some(io_err) = error.downcast_ref::<io::Error>()
        && io_err.kind() == io::ErrorKind::PermissionDenied
    {
        return ClipboardError::Denied;
    }
    match classify_error(error.as_ref()) {
        FlowEnd::AdmissionDenied => ClipboardError::Denied,
        FlowEnd::PeerStop(code) => clipboard_stop_error(code).unwrap_or(ClipboardError::Transport),
        _ => ClipboardError::Transport,
    }
}

fn abort_file_channel(
    writer: &mut ChannelWriter,
    abort_driver: &CancellationToken,
    active_transport: &ActiveTransport,
    error: ClipboardError,
) {
    writer.abort();
    abort_driver.cancel();
    if let Some(transport) = active_transport.lock().unwrap().as_ref() {
        transport.abort(clipboard_stop_code(error), b"clipboard file aborted");
    }
}

async fn send_file_channel_unavailable(
    writer: &mut ChannelWriter,
    reader: &mut ChannelReader,
    abort_driver: &CancellationToken,
    active_transport: &ActiveTransport,
    error: ClipboardError,
) {
    let reply_sent = tokio::time::timeout(OPERATION_TIMEOUT, async {
        write_channel_frame(writer, &Reply::from(error)).await?;
        writer.finish().map_err(|_| ClipboardError::Transport)?;
        let _ = reader.read_ready(1).await;
        Ok::<(), ClipboardError>(())
    })
    .await;
    if reply_sent.is_err() {
        abort_file_channel(writer, abort_driver, active_transport, error);
    }
}

async fn write_channel_frame<T: serde::Serialize>(
    writer: &mut ChannelWriter,
    value: &T,
) -> Result<(), ClipboardError> {
    let payload = serde_json::to_vec(value).map_err(|_| ClipboardError::Protocol)?;
    let len = u32::try_from(payload.len()).map_err(|_| ClipboardError::Protocol)?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    writer
        .write_bytes(Bytes::from(frame))
        .await
        .map_err(|_| ClipboardError::Transport)
}

async fn read_exact_channel(
    reader: &mut ChannelReader,
    mut buf: &mut [u8],
) -> Result<(), ClipboardError> {
    while !buf.is_empty() {
        let count = reader
            .read(buf)
            .await
            .map_err(|_| ClipboardError::Transport)?;
        if count == 0 {
            return Err(ClipboardError::Transport);
        }
        buf = &mut buf[count..];
    }
    Ok(())
}

async fn read_channel_frame<T: serde::de::DeserializeOwned>(
    reader: &mut ChannelReader,
) -> Result<T, ClipboardError> {
    let mut header = [0u8; 4];
    read_exact_channel(reader, &mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > 16 * 1024 {
        return Err(ClipboardError::Protocol);
    }
    let mut payload = vec![0u8; len];
    read_exact_channel(reader, &mut payload).await?;
    serde_json::from_slice(&payload).map_err(|_| ClipboardError::Protocol)
}

async fn send_paste_rpc(
    session: &Session,
    permit: &PeerPermit,
    request: &Request,
) -> Result<Reply, ClipboardError> {
    let (connection, mut stream, version) = outgoing(session, permit).await?;
    if version != WireVersion::Files {
        connection.end(b"clipboard unsupported");
        return Err(ClipboardError::Unsupported);
    }
    send_request(&mut stream, request).await?;
    let reply = clipboard::receive(&mut stream).await?;
    clipboard::expect_end(&mut stream).await?;
    connection.end(b"clipboard paste rpc");
    Ok(reply)
}

async fn send_request(stream: &mut DataStream, request: &Request) -> Result<(), ClipboardError> {
    clipboard::send(stream, request).await?;
    finish(stream)
}

impl NativeClipboard {
    pub(crate) async fn enable_with_host(
        self: &Arc<Self>,
        runtime: &NativeClientRuntime,
        host: Arc<dyn ClipboardHost>,
        changes: watch::Receiver<Snapshot>,
        renders: mpsc::Receiver<RenderRequest>,
        wake: Arc<Notify>,
    ) -> Result<ClipboardStatus, ClientError> {
        let _setup = self.setup.lock().await;
        self.enable_with_host_locked(runtime, host, changes, renders, wake)
            .await
    }

    async fn enable_with_host_locked(
        self: &Arc<Self>,
        runtime: &NativeClientRuntime,
        host: Arc<dyn ClipboardHost>,
        mut changes: watch::Receiver<Snapshot>,
        renders: mpsc::Receiver<RenderRequest>,
        wake: Arc<Notify>,
    ) -> Result<ClipboardStatus, ClientError> {
        if self.status().enabled {
            host.close().await;
            return Ok(self.status());
        }
        if !host.is_available() {
            host.close().await;
            return Err(ClipboardError::Unavailable.into());
        }
        // Ignore the host's pre-start value. Android starts observing only
        // after activation; its first readable snapshot is a separate update.
        changes.borrow_and_update();
        if let Err(error) = runtime
            .policy
            .commit_clipboard(true, true, || {
                self.start_host(runtime, host.clone(), changes, renders, wake);
            })
            .await
        {
            host.close().await;
            return Err(error);
        }
        Ok(self.status())
    }

    fn start_host(
        self: &Arc<Self>,
        runtime: &NativeClientRuntime,
        host: Arc<dyn ClipboardHost>,
        changes: watch::Receiver<Snapshot>,
        renders: mpsc::Receiver<RenderRequest>,
        wake: Arc<Notify>,
    ) {
        let capability = host.capability();
        let session = Arc::new(Session {
            host,
            node: runtime.node.clone(),
            services: runtime.services.clone(),
            resources: runtime.resources.clone(),
            wake,
            pull: Notify::new(),
            pull_peers: SyncMutex::new(BTreeSet::new()),
            deadlines_changed: Notify::new(),
            cancel: CancellationToken::new(),
        });
        {
            let mut file_runtime = self.file_channel_runtime.lock().unwrap();
            file_runtime.cancel = CancellationToken::new();
            file_runtime.accepting = true;
        }
        {
            let mut state = self.state.lock().unwrap();
            state.status.enabled = true;
            state.status.capability = capability;
        }
        session.wake.notify_one();
        {
            let mut running = self.running.lock().unwrap();
            #[cfg(any(target_os = "android", test))]
            let host_session = {
                session.host.start_session();
                HostSessionGuard(session.host.clone())
            };
            let task = tokio::spawn(self.clone().monitor(
                session.clone(),
                changes,
                renders,
                #[cfg(any(target_os = "android", test))]
                host_session,
            ));
            *running = Some(Running { session, task });
        }
    }

    pub(crate) fn render_outcome_callback(
        self: &Arc<Self>,
    ) -> Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync> {
        let weak = Arc::downgrade(self);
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
        })
    }
}

impl NativeClient {
    pub async fn enable_clipboard(&self) -> Result<serde_json::Value, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let relay = &runtime.clipboard;
        // Serialize generation reservation with disable. stop_now can cancel
        // desktop readiness without waiting for this lock.
        let _setup = relay.setup.lock().await;
        #[cfg(not(target_os = "android"))]
        if relay.status().enabled {
            return self.clipboard_status().await;
        }
        #[cfg(target_os = "android")]
        if let Some(session) = relay.session() {
            if relay.status().enabled && session.host.is_available() {
                return self.clipboard_status().await;
            }
            relay.close_locked().await;
        }
        let starting = relay.starting.lock().unwrap().clone();
        let (render, renders) = mpsc::channel(16);
        let wake = Arc::new(Notify::new());
        let startup =
            LocalClipboardHost::start_async(render, wake.clone(), relay.render_outcome_callback());
        let (host, changes) = match tokio::select! {
            biased;
            _ = starting.cancelled() => return Err(ClipboardError::Stopped.into()),
            result = startup => result,
        } {
            Ok(started) => started,
            Err(error) => {
                relay.state.lock().unwrap().record_error_only(error);
                return Err(error.into());
            }
        };
        relay
            .enable_with_host_locked(&runtime, host, changes, renders, wake)
            .await?;
        self.ensure_members_default_allow(crate::service_policy::Service::Clipboard)
            .await;
        self.clipboard_status().await
    }

    pub(crate) async fn enable_clipboard_with_host(
        &self,
        host: Arc<crate::windows_service::collab_clipboard::ServiceClipboardHost>,
        changes: watch::Receiver<Snapshot>,
        renders: mpsc::Receiver<RenderRequest>,
        wake: Arc<Notify>,
    ) -> Result<serde_json::Value, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let clipboard = Arc::downgrade(&runtime.clipboard);
        host.set_on_detach(Arc::new(move || {
            if let Some(clipboard) = clipboard.upgrade() {
                clipboard.retire_companion_state();
            }
        }));
        runtime
            .clipboard
            .enable_with_host(&runtime, host, changes, renders, wake)
            .await?;
        self.clipboard_status().await
    }

    pub async fn disable_clipboard(&self) -> Result<(), ClientError> {
        self.runtime().disable_clipboard().await
    }

    pub async fn clipboard_status(&self) -> Result<serde_json::Value, ClientError> {
        let status = self.runtime().clipboard.status_with_capability().await;
        Ok(serde_json::to_value(status)?)
    }

    pub fn set_clipboard_allow_images(&self, allow: bool) {
        self.runtime().clipboard.set_allow_images(allow);
    }

    pub fn clipboard_allow_images(&self) -> bool {
        self.runtime().clipboard.allow_images()
    }
}

impl NativeClientRuntime {
    pub(crate) async fn disable_clipboard(&self) -> Result<(), ClientError> {
        self.clipboard.stop_now();
        let _setup = self.clipboard.setup.lock().await;
        self.clipboard.close_locked().await;
        let capable = self.clipboard.idle_capability().await.read;
        self.policy.commit_clipboard(capable, false, || {}).await
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::{ClipboardError, HostRevision, can_refresh_after_wait, should_rollback_latest};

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

    #[test]
    fn rollback_latest_classifies_transient_vs_terminal_errors() {
        for transient in [
            ClipboardError::Transport,
            ClipboardError::Unavailable,
            ClipboardError::SourceUnavailable,
            ClipboardError::Read,
            ClipboardError::Busy,
            ClipboardError::Write,
            ClipboardError::Denied,
            ClipboardError::Disabled,
            ClipboardError::Stopped,
        ] {
            assert!(
                should_rollback_latest(transient),
                "{transient:?} should roll back dedup watermark"
            );
        }
        for terminal in [
            ClipboardError::Gone,
            ClipboardError::Unsupported,
            ClipboardError::Protocol,
            ClipboardError::TooLarge,
            ClipboardError::RepresentationTooLarge,
            ClipboardError::SnapshotChanged,
        ] {
            assert!(
                !should_rollback_latest(terminal),
                "{terminal:?} should not roll back dedup watermark"
            );
        }
    }
}

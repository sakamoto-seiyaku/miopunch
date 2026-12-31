//! Conn #3 (`PipeRole::UserCollab`) multiplexed collaboration bridge between
//! the Session 0 Host Service (`CollabHub`) and the active console Session N
//! User Companion (`CollabClient`).
//!
//! Guarantees:
//! - Bounded queues everywhere (no `unbounded_channel`):
//!   - Outbound IPC frame queue: `COLLAB_OUTBOUND_QUEUE_CAP` (128)
//!   - Reliable control inbox: `COLLAB_INBOX_QUEUE_CAP` (256)
//!   - In-flight RPCs per direction: `COLLAB_MAX_INFLIGHT_RPCS` (64)
//!   - Per-stream bulk chunk window: `COLLAB_WINDOW_CHUNKS` (8 × 256 KiB = 2 MiB)
//! - Writer exit/timeout immediately cancels `conn_cancel` and fails all
//!   pending RPC oneshots & active bulk stream channels.
//! - Generation-fenced `CollabHub::detach(bridge_id, reason)` tears down
//!   synchronously within `<= 2s` without ever clobbering a newer reattached session.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Notify, Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{
    collab_proto::{
        CAP_CLIPBOARD_V1, CAP_FILE_DRAG_V1, COLLAB_CHUNK_MAX_PAYLOAD, COLLAB_INBOX_QUEUE_CAP,
        COLLAB_MAX_INFLIGHT_RPCS, COLLAB_OUTBOUND_QUEUE_CAP, COLLAB_WINDOW_CHUNKS,
        CollabChunkHeader, CollabControl,
    },
    ipc::{
        BinaryChannelKind, BinaryFrame, ControlMessage, FrameReader, HANDSHAKE_TIMEOUT,
        IPC_VERSION, IpcError, IpcFrame, OwnedFrame, PipeRole, ValidatedPipeClient, WRITE_TIMEOUT,
        write_control_with_timeout, write_frame_with_timeout,
    },
};

fn closed_err() -> IpcError {
    IpcError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "Conn #3 UserCollab bridge closed",
    ))
}

/// Maximum time allowed for Conn #3 reader/writer/dispatch tasks to drain on teardown.
pub const COLLAB_TEARDOWN_BUDGET: Duration = Duration::from_millis(1200);
/// Default timeout for a single Conn #3 control RPC.
pub const COLLAB_DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// One decoded bulk chunk packet delivered to an [`IncomingCollabStream`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabChunkPacket {
    pub offset_or_seq: u64,
    pub payload: Vec<u8>,
}

type ChunkBody = miocube_types::host_ipc::frame::BinaryPayload<zeroize::Zeroizing<Vec<u8>>>;
type RoutedChunk = (u64, ChunkBody);

struct IncomingStreamSink {
    tx: mpsc::Sender<Result<RoutedChunk, IpcError>>,
    expected_channel: BinaryChannelKind,
    expected_subkind: u8,
    terminal: Arc<Mutex<Option<IpcError>>>,
}

struct OutgoingStreamState {
    credits: Arc<Semaphore>,
    cancel: CancellationToken,
}

// A successful pin stays provisional through oneshot delivery. A missing
// waiter and cancellation after send both drop the same generation's reply.
struct PendingReply {
    message: Option<CollabControl>,
    outbound: mpsc::Sender<IpcFrame>,
    cancel: CancellationToken,
}

impl PendingReply {
    fn adopt(mut self) -> CollabControl {
        self.message.take().expect("unconsumed collab reply")
    }
}

impl Drop for PendingReply {
    fn drop(&mut self) {
        if let Some(CollabControl::ClipboardPinFilesResponse {
            result: Ok((selection_id, _)),
            ..
        }) = self.message.take()
        {
            let frame = IpcFrame::Control(ControlMessage::CollabMessage {
                message: CollabControl::ClipboardUnpinFiles { selection_id },
            });
            if self.outbound.try_send(frame).is_err() {
                // A lost lifecycle edge requires physical teardown.
                self.cancel.cancel();
            }
        }
    }
}

use super::collab_proto::{
    CAP_NOTIFICATIONS_V1, NOTIFICATION_FRAME_LIMIT, NOTIFICATION_QUEUE_CAP, NotificationFrame,
    NotificationPayload,
};
use crate::native_notifications::{
    NativeNotifications, NotificationBridgeHandle, NotificationBridgeUpdate,
};
use miocube_core::notifications::{MAX_CARDS, Suspension};
use miocube_types::{
    NodeId,
    notifications::{
        NotificationCapabilityState as Capability, NotificationCounter, NotificationFeedItemDto,
        NotificationHostEvent as Event, NotificationId,
    },
};
use std::sync::Weak;

type TimedNotification = (u64, std::time::Instant, NotificationFrame);

impl From<NotificationBridgeUpdate> for NotificationFrame {
    fn from(update: NotificationBridgeUpdate) -> Self {
        match update {
            NotificationBridgeUpdate::Command(command) => Self::Command(command),
            NotificationBridgeUpdate::ReplaceScopeDrawer {
                scope,
                epoch,
                items,
            } => Self::Recovery {
                user_session: scope.user_session,
                origin_device_id: scope.peer,
                epoch,
                items,
            },
        }
    }
}

// Two items fit in one 16 KiB frame even with maximum preview fields.
const RECOVERY_ITEMS_PER_FRAME: usize = 2;

struct IncomingRecovery {
    generation: u64,
    first_received: std::time::Instant,
    user_session: NotificationCounter,
    origin_device_id: NodeId,
    epoch: NotificationId,
    total: usize,
    items: Vec<NotificationFeedItemDto>,
}

/// Independent inbox and outbox. The terminal edge replaces the entire
/// outbox, so a saturated queue cannot prevent retirement or its receipt.
pub(crate) struct NotificationLane {
    id: u64,
    server: bool,
    generation: AtomicU64,
    incoming: mpsc::Sender<TimedNotification>,
    receiver: Mutex<Option<mpsc::Receiver<TimedNotification>>>,
    pending: Mutex<std::collections::VecDeque<CollabControl>>,
    writable: Notify,
    pub(crate) stopped: CancellationToken,
    cleared: CancellationToken,
}

impl NotificationLane {
    fn new(id: u64, server: bool) -> Self {
        let (incoming, rx) = mpsc::channel(NOTIFICATION_QUEUE_CAP);
        Self {
            id,
            server,
            generation: AtomicU64::new(0),
            incoming,
            receiver: Mutex::new(Some(rx)),
            pending: Mutex::default(),
            writable: Notify::new(),
            stopped: CancellationToken::new(),
            cleared: CancellationToken::new(),
        }
    }

    pub(crate) fn take_receiver(self: &Arc<Self>) -> Option<NotificationInbox> {
        Some(NotificationInbox {
            lane: Arc::downgrade(self),
            incoming: self.receiver.lock().unwrap().take()?,
            recovering: None,
        })
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(super) fn configure(&self, generation: u64, enabled: bool) -> bool {
        {
            let mut pending = self.pending.lock().unwrap();
            if self.stopped.is_cancelled() {
                return false;
            }
            pending.clear();
            self.generation.store(generation, Ordering::Release);
        }
        self.send_at(generation, NotificationFrame::Configure { enabled })
    }

    fn envelope(&self, frame: NotificationFrame) -> Option<CollabControl> {
        let raw = serde_json::to_string(&frame).ok()?;
        (raw.len() <= NOTIFICATION_FRAME_LIMIT).then(|| CollabControl::Notification {
            bridge_id: self.id,
            bridge_generation: self.generation(),
            payload: NotificationPayload(raw),
        })
    }

    fn append_recovery(
        &self,
        pending: &mut std::collections::VecDeque<CollabControl>,
        frame: NotificationFrame,
    ) -> bool {
        let NotificationFrame::Recovery {
            user_session,
            origin_device_id,
            epoch,
            items,
        } = frame
        else {
            unreachable!("only a complete recovery can be queued here");
        };
        let total = items.len();
        if !self.server || total > MAX_CARDS {
            return false;
        }
        let count = total.div_ceil(RECOVERY_ITEMS_PER_FRAME).max(1);
        if count > NOTIFICATION_QUEUE_CAP - pending.len() {
            return false;
        }
        let original_len = pending.len();
        let mut items = items.into_iter();
        for part in 0..count {
            let frame = NotificationFrame::RecoveryPart {
                user_session,
                origin_device_id,
                epoch,
                offset: part * RECOVERY_ITEMS_PER_FRAME,
                total,
                items: items.by_ref().take(RECOVERY_ITEMS_PER_FRAME).collect(),
            };
            let Some(frame) = self.envelope(frame) else {
                pending.truncate(original_len);
                return false;
            };
            pending.push_back(frame);
        }
        true
    }

    pub(crate) fn send(&self, frame: NotificationFrame) -> bool {
        self.send_at(self.generation(), frame)
    }

    pub(crate) fn send_at(&self, generation: u64, frame: NotificationFrame) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if self.stopped.is_cancelled() || self.generation() != generation {
            return false;
        }
        // A lock edge supersedes every unsent user action, even when the
        // companion was about to overflow its independent outbox.
        if matches!(frame, NotificationFrame::Event(Event::Lost { .. })) {
            pending.clear();
        }
        let queued = match frame {
            NotificationFrame::Recovery { .. } => self.append_recovery(&mut pending, frame),
            NotificationFrame::RecoveryPart { .. } => false,
            _ if pending.len() < NOTIFICATION_QUEUE_CAP => {
                self.envelope(frame).is_some_and(|message| {
                    pending.push_back(message);
                    true
                })
            }
            _ => false,
        };
        if queued {
            self.writable.notify_one();
            return true;
        }
        drop(pending);
        self.stop();
        false
    }

    fn terminal(&self, frame: NotificationFrame) {
        let mut pending = self.pending.lock().unwrap();
        if self.stopped.is_cancelled() && matches!(frame, NotificationFrame::Stop) {
            return;
        }
        self.stopped.cancel();
        pending.clear();
        if let Some(message) = self.envelope(frame) {
            pending.push_back(message);
            self.writable.notify_one();
        }
    }

    pub(crate) fn stop(&self) {
        self.terminal(NotificationFrame::Stop);
    }

    #[cfg(any(windows, test))]
    pub(crate) fn confirm_cleared(&self) {
        self.terminal(NotificationFrame::Cleared);
    }

    fn accept(&self, id: u64, generation: u64, payload: NotificationPayload) {
        if id != self.id || payload.0.len() > NOTIFICATION_FRAME_LIMIT {
            return self.stop();
        }
        let Ok(frame) = serde_json::from_str::<NotificationFrame>(&payload.0) else {
            return self.stop();
        };
        let current = self.generation();
        if !self.server
            && matches!(
                frame,
                NotificationFrame::Configure { .. } | NotificationFrame::Stop
            )
            && generation > current
        {
            let mut pending = self.pending.lock().unwrap();
            if !self.stopped.is_cancelled() {
                pending.clear();
            }
            self.generation.store(generation, Ordering::Release);
        } else if generation != current {
            if generation > current {
                self.stop();
            }
            return;
        }
        match frame {
            NotificationFrame::Cleared if self.server => {
                // Cleared can supersede an unsent Stop in the companion outbox.
                self.stop();
                self.cleared.cancel();
            }
            NotificationFrame::Stop => self.stop(),
            _ if self.stopped.is_cancelled() => (),
            _ if generation == 0 => self.stop(),
            NotificationFrame::Command(_)
            | NotificationFrame::Start { .. }
            | NotificationFrame::RecoveryPart { .. }
                if self.server =>
            {
                self.stop()
            }
            NotificationFrame::Event(_) | NotificationFrame::Capabilities { .. }
                if !self.server =>
            {
                self.stop()
            }
            NotificationFrame::Configure { .. } if self.server || generation <= current => {
                self.stop()
            }
            _ => {
                if self
                    .incoming
                    .try_send((generation, std::time::Instant::now(), frame))
                    .is_err()
                {
                    self.stop();
                }
            }
        }
    }

    async fn next(&self) -> Option<CollabControl> {
        self.writable.notified().await;
        let mut pending = self.pending.lock().unwrap();
        let next = pending.pop_front();
        if !pending.is_empty() {
            self.writable.notify_one();
        }
        next
    }
}

/// Reassemble at the existing inbox's read boundary so every physical
/// fragment still consumes a queue slot until it is read. Only one partial
/// recovery can be retained; the caller receives no incremental card updates.
pub(crate) struct NotificationInbox {
    lane: Weak<NotificationLane>,
    incoming: mpsc::Receiver<TimedNotification>,
    recovering: Option<IncomingRecovery>,
}

impl NotificationInbox {
    pub(crate) async fn recv(&mut self) -> Option<TimedNotification> {
        while let Some(frame) = self.incoming.recv().await {
            match self.assemble(frame) {
                Ok(Some(frame)) => return Some(frame),
                Ok(None) => {}
                Err(()) => {
                    if let Some(lane) = self.lane.upgrade() {
                        lane.stop();
                    }
                    return None;
                }
            }
        }
        None
    }

    #[cfg(any(windows, test))]
    pub(crate) fn try_recv(&mut self) -> Result<TimedNotification, mpsc::error::TryRecvError> {
        loop {
            let frame = self.incoming.try_recv()?;
            match self.assemble(frame) {
                Ok(Some(frame)) => return Ok(frame),
                Ok(None) => {}
                Err(()) => {
                    if let Some(lane) = self.lane.upgrade() {
                        lane.stop();
                    }
                    return Err(mpsc::error::TryRecvError::Disconnected);
                }
            }
        }
    }

    fn assemble(
        &mut self,
        (generation, received, frame): TimedNotification,
    ) -> Result<Option<TimedNotification>, ()> {
        let lane = self.lane.upgrade().ok_or(())?;
        let current = lane.generation();
        let recovering = &mut self.recovering;
        if recovering
            .as_ref()
            .is_some_and(|batch| batch.generation != current)
        {
            recovering.take();
        }
        if generation != current {
            return Ok(None);
        }
        let NotificationFrame::RecoveryPart {
            user_session,
            origin_device_id,
            epoch,
            offset,
            total,
            items,
        } = frame
        else {
            return if recovering.is_none() {
                Ok(Some((generation, received, frame)))
            } else {
                Err(())
            };
        };

        if total > MAX_CARDS
            || offset > total
            || (total > 0 && offset == total)
            || items.len() != (total - offset).min(RECOVERY_ITEMS_PER_FRAME)
        {
            return Err(());
        }
        if offset == 0 && recovering.is_none() {
            *recovering = Some(IncomingRecovery {
                generation,
                first_received: received,
                user_session,
                origin_device_id,
                epoch,
                total,
                items: Vec::with_capacity(total),
            });
        }
        let batch = recovering.as_mut().ok_or(())?;
        if batch.user_session != user_session
            || batch.origin_device_id != origin_device_id
            || batch.epoch != epoch
            || batch.total != total
            || batch.items.len() != offset
        {
            return Err(());
        }
        batch.items.extend(items);
        if batch.items.len() < total {
            return Ok(None);
        }
        let batch = recovering.take().unwrap();
        Ok(Some((
            generation,
            batch.first_received,
            NotificationFrame::Recovery {
                user_session,
                origin_device_id,
                epoch,
                items: batch.items,
            },
        )))
    }
}

impl CollabConn {
    pub(crate) fn notification_lane(&self) -> Option<Arc<NotificationLane>> {
        self.shared.notifications.clone()
    }
}

impl CollabHub {
    pub(super) fn set_notifications_suspended(
        &self,
        suspended: bool,
    ) -> Option<Arc<NotificationLane>> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        self.notifications_suspended
            .store(suspended, Ordering::Release);
        if suspended && let Some(lane) = self.active().and_then(|a| a.conn.notification_lane()) {
            lane.stop();
            return Some(lane);
        }
        None
    }
}

impl NotificationLane {
    pub(super) async fn wait_cleared(&self) -> Result<(), IpcError> {
        tokio::time::timeout(COLLAB_TEARDOWN_BUDGET, self.cleared.cancelled())
            .await
            .map_err(|_| IpcError::Timeout("companion notification cleanup"))
    }
}

struct AttachedNotifications {
    runtime: Arc<NativeNotifications>,
    session: miocube_types::notifications::NotificationCounter,
}

impl Drop for AttachedNotifications {
    fn drop(&mut self) {
        self.runtime
            .detach_bridge(self.session, Suspension::Detached);
    }
}

type CurrentNotifications = Arc<Mutex<Option<AttachedNotifications>>>;

pub(super) struct NotificationService {
    host: Weak<super::user_bridge::ServiceNodeHost>,
    active: Mutex<Option<(u64, CurrentNotifications)>>,
}

impl NotificationService {
    pub(super) fn new(host: Weak<super::user_bridge::ServiceNodeHost>) -> Self {
        Self {
            host,
            active: Mutex::default(),
        }
    }

    async fn forward(
        host: Weak<super::user_bridge::ServiceNodeHost>,
        attachment: CollabAttachment,
        lane: Arc<NotificationLane>,
        current: CurrentNotifications,
    ) {
        let Some(mut rx) = lane.take_receiver() else {
            return;
        };
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        let mut runtime: Option<Arc<NativeNotifications>> = None;
        let mut node = Weak::new();
        let mut enabled = false;
        let mut handle: Option<NotificationBridgeHandle<NotificationBridgeUpdate>> = None;
        let mut generation = attachment.companion_generation;
        let mut rebind = false;
        loop {
            // Fair selection prevents a burst of capture events from starving
            // ClearScope. The connection and stop fences are rechecked below.
            let frame = tokio::select! {
                _ = attachment.conn.cancel_token().cancelled() => break,
                _ = lane.stopped.cancelled() => break,
                _ = tick.tick() => None,
                message = rx.recv() => {
                    let Some((id, _, message)) = message else { break };
                    if id != generation { continue; }
                    Some(message)
                }
                update = async { handle.as_mut().unwrap().commands.recv().await }, if handle.is_some() => {
                    match update {
                        Some(update) => Some(NotificationFrame::from(update)),
                        None => {
                            // Migration closes the old handle before rebinding.
                            handle = None;
                            rebind = true;
                            None
                        },
                    }
                }
            };
            let Some(host) = host.upgrade() else { break };
            // The public NativeNotifications handle is stable across a
            // migration. Retire the OS baseline when the actual node changes.
            let client = host.active_client();
            let live = client
                .as_ref()
                .map(|c| Arc::downgrade(&c.runtime()))
                .unwrap_or_default();
            let sharing = client
                .as_ref()
                .is_some_and(|c| c.notification_status().enabled);
            let changed = !Weak::ptr_eq(&node, &live);
            let mut attached = current.lock().unwrap();
            if !attachment.conn.is_open() || lane.stopped.is_cancelled() {
                break;
            }
            if rebind || changed || sharing != enabled {
                rebind = false;
                attached.take();
                handle = None;
                node = live;
                runtime = client.map(|c| c.notifications().clone());
                enabled = sharing;
                let Some(next) = generation.checked_add(1) else {
                    break;
                };
                generation = next;
                if !lane.configure(generation, enabled) {
                    break;
                }
                continue;
            }
            let (Some(runtime), Some(frame)) = (&runtime, frame) else {
                continue;
            };
            if let Some(session) = frame.session()
                && !handle.as_ref().is_some_and(|h| h.user_session == session)
            {
                continue;
            }
            match frame {
                NotificationFrame::Capabilities { capture, popup } => {
                    if !enabled && capture == Capability::Ready {
                        break;
                    }
                    runtime.set_capabilities(capture, Capability::Ready, popup);
                    if handle.is_none() {
                        let bridge = runtime.attach_recovery_bridge();
                        let session = bridge.user_session;
                        *attached = Some(AttachedNotifications {
                            runtime: runtime.clone(),
                            session,
                        });
                        lane.send(NotificationFrame::Start {
                            user_session: session,
                        });
                        handle = Some(bridge);
                    }
                }
                NotificationFrame::Event(Event::Lost { .. }) => {
                    attached.take();
                    handle = None;
                    let mut pending = lane.pending.lock().unwrap();
                    if lane.stopped.is_cancelled() {
                        break;
                    }
                    pending.clear();
                    drop(pending);
                    runtime.set_capabilities(
                        Capability::Suspended,
                        Capability::Suspended,
                        Capability::Suspended,
                    );
                }
                NotificationFrame::Event(event) => {
                    if matches!(event, Event::Post { .. } | Event::Remove { .. })
                        && (!enabled || runtime.status().capture != Capability::Ready)
                    {
                        continue;
                    }
                    if let Some(bridge) = &handle
                        && bridge.events.try_send(event).is_err()
                    {
                        break;
                    }
                }
                NotificationFrame::Command(_) | NotificationFrame::Recovery { .. } => {
                    lane.send_at(generation, frame);
                }
                _ => break,
            }
        }
        current.lock().unwrap().take();
        lane.stop();
    }
}

impl CollabSubsystemHandler for NotificationService {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_NOTIFICATIONS_V1]
    }

    fn on_attach(&self, a: &CollabAttachment) {
        let Some(lane) = a.conn.notification_lane() else {
            return;
        };
        if a.pid == 0
            || a.session_id == 0
            || a.session_id != a.conn.session_id()
            || a.bridge_id != lane.id
            || a.companion_generation == 0
        {
            return lane.stop();
        }
        let current: CurrentNotifications = Arc::default();
        *self.active.lock().unwrap() = Some((a.bridge_id, Arc::clone(&current)));
        tokio::spawn(Self::forward(self.host.clone(), a.clone(), lane, current));
    }

    fn on_detach(&self, id: u64, _: &str) {
        let mut active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|(bridge, _)| *bridge == id)
            && let Some((_, current)) = active.take()
        {
            current.lock().unwrap().take();
        }
    }

    fn handle_message(self: Arc<Self>, _: u64, _: &Arc<CollabConn>, _: &CollabControl) -> bool {
        false // The mux routes private messages before ordinary RPC dispatch.
    }
}

struct ConnSharedState {
    notifications: Option<Arc<NotificationLane>>,
    closed: AtomicBool,
    terminal_reason: Mutex<Option<&'static str>>,
    pending_rpcs: Mutex<HashMap<u64, oneshot::Sender<Result<PendingReply, IpcError>>>>,
    incoming_streams: Mutex<HashMap<u64, IncomingStreamSink>>,
    outgoing_streams: Mutex<HashMap<u64, Arc<OutgoingStreamState>>>,
    pending_credits: Mutex<HashMap<u64, u32>>,
    credit_notify: Notify,
    desired_drag_edge: Mutex<Option<CollabControl>>,
    drag_edge_notify: Notify,
}

impl ConnSharedState {
    fn new(notifications: Option<Arc<NotificationLane>>) -> Self {
        Self {
            notifications,
            closed: AtomicBool::new(false),
            terminal_reason: Mutex::new(None),
            pending_rpcs: Mutex::new(HashMap::new()),
            incoming_streams: Mutex::new(HashMap::new()),
            outgoing_streams: Mutex::new(HashMap::new()),
            pending_credits: Mutex::new(HashMap::new()),
            credit_notify: Notify::new(),
            desired_drag_edge: Mutex::new(None),
            drag_edge_notify: Notify::new(),
        }
    }

    fn record_terminal_reason(&self, reason: &'static str) {
        let mut slot = self
            .terminal_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(reason);
        }
    }

    fn terminal_reason(&self) -> Option<&'static str> {
        *self
            .terminal_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn add_credit(&self, stream_id: u64, chunks: u32) {
        let mut pending = self
            .pending_credits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(stream_id).or_default();
        *entry = entry.saturating_add(chunks);
        drop(pending);
        self.credit_notify.notify_one();
    }

    fn take_credit(&self) -> Option<CollabControl> {
        let mut pending = self
            .pending_credits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stream_id = pending.keys().next().copied()?;
        let chunks = pending.remove(&stream_id)?;
        if !pending.is_empty() {
            self.credit_notify.notify_one();
        }
        Some(CollabControl::StreamCredit { stream_id, chunks })
    }

    fn remove_credit(&self, stream_id: u64) {
        self.pending_credits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stream_id);
    }

    /// Marks the connection closed and fails every pending RPC waiter, incoming
    /// stream receiver, and outgoing stream sender immediately.
    fn fail_all_pending(&self, reason: &str) {
        self.closed.store(true, Ordering::Release);
        if let Some(lane) = self.notifications.as_ref() {
            lane.stop();
        }

        let rpcs: Vec<_> = {
            let mut map = self.pending_rpcs.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().collect()
        };
        for (_, tx) in rpcs {
            let _ = tx.send(Err(closed_err()));
        }

        let incoming: Vec<_> = {
            let mut map = self
                .incoming_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.drain().collect()
        };
        for (_, sink) in incoming {
            *sink.terminal.lock().unwrap_or_else(|e| e.into_inner()) = Some(closed_err());
        }

        let outgoing: Vec<_> = {
            let mut map = self
                .outgoing_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.drain().collect()
        };
        for (_, st) in outgoing {
            st.cancel.cancel();
        }
        debug!(%reason, "failed all pending Conn #3 RPCs and bulk streams");
    }
}

/// Symmetric multiplexed Conn #3 transport handle used by both the Service
/// (`CollabHub`) and the User Companion (`CollabClient`).
pub struct CollabConn {
    bridge_id: u64,
    session_id: u32,
    capabilities: Vec<String>,
    outbound_tx: mpsc::Sender<IpcFrame>,
    cancel: CancellationToken,
    rpc_permits: Arc<Semaphore>,
    next_req_id: AtomicU64,
    next_stream_id: AtomicU64,
    next_clipboard_id: AtomicU64,
    shared: Arc<ConnSharedState>,
}

impl CollabConn {
    #[allow(clippy::too_many_arguments)]
    fn spawn_from_stream<S>(
        stream: S,
        mut reader: FrameReader,
        bridge_id: u64,
        session_id: u32,
        capabilities: Vec<String>,
        is_server: bool,
        cancel: CancellationToken,
        start: impl FnOnce(&Arc<Self>) -> Option<ControlMessage>,
    ) -> (
        Arc<Self>,
        mpsc::Receiver<CollabControl>,
        JoinHandle<Result<(), IpcError>>,
        JoinHandle<Result<(), IpcError>>,
    )
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let (outbound_tx, outbound_rx) = mpsc::channel(COLLAB_OUTBOUND_QUEUE_CAP);
        let (inbox_tx, inbox_rx) = mpsc::channel(COLLAB_INBOX_QUEUE_CAP);
        let notifications = capabilities
            .iter()
            .any(|c| c == CAP_NOTIFICATIONS_V1)
            .then(|| Arc::new(NotificationLane::new(bridge_id, is_server)));
        let shared = Arc::new(ConnSharedState::new(notifications));

        // Odd IDs for Service, even IDs for Companion so stream IDs never collide in logs or maps.
        let initial_stream_id = if is_server { 1 } else { 2 };
        let conn = Arc::new(Self {
            bridge_id,
            session_id,
            capabilities,
            outbound_tx: outbound_tx.clone(),
            cancel: cancel.clone(),
            rpc_permits: Arc::new(Semaphore::new(COLLAB_MAX_INFLIGHT_RPCS)),
            next_req_id: AtomicU64::new(1),
            next_stream_id: AtomicU64::new(initial_stream_id),
            next_clipboard_id: AtomicU64::new(1),
            shared: Arc::clone(&shared),
        });

        let first_frame = start(&conn);
        let writer_cancel = cancel.clone();
        let writer_shared = Arc::clone(&shared);
        let writer_task = tokio::spawn(async move {
            let res = async {
                if let Some(first_frame) = first_frame {
                    tokio::select! {
                        biased;
                        _ = writer_cancel.cancelled() => return Ok(()),
                        result = write_control_with_timeout(&mut write_half, &first_frame, WRITE_TIMEOUT) => result?,
                    }
                }
                run_writer_loop(
                    write_half,
                    outbound_rx,
                    Arc::clone(&writer_shared),
                    writer_cancel.clone(),
                )
                .await
            }
            .await;
            writer_shared.record_terminal_reason(if res.is_err() {
                "writer_error"
            } else {
                "writer_closed"
            });
            writer_cancel.cancel();
            writer_shared.fail_all_pending("writer_exited");
            res
        });

        let reader_cancel = cancel.clone();
        let reader_shared = Arc::clone(&shared);
        let reader_outbound = outbound_tx;
        let reader_task = tokio::spawn(async move {
            let res = run_reader_loop(
                read_half,
                &mut reader,
                reader_outbound,
                inbox_tx,
                Arc::clone(&reader_shared),
                reader_cancel.clone(),
            )
            .await;
            reader_shared.record_terminal_reason(if res.is_err() {
                "reader_error"
            } else {
                "peer_eof"
            });
            reader_cancel.cancel();
            reader_shared.fail_all_pending("reader_exited");
            res
        });

        (conn, inbox_rx, reader_task, writer_task)
    }

    pub fn bridge_id(&self) -> u64 {
        self.bridge_id
    }

    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn capabilities(&self) -> &[String] {
        &self.capabilities
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn is_open(&self) -> bool {
        !self.cancel.is_cancelled() && !self.shared.is_closed()
    }

    pub fn allocate_stream_id(&self) -> u64 {
        self.next_stream_id.fetch_add(2, Ordering::Relaxed)
    }

    pub fn next_stream_id(&self) -> u64 {
        self.allocate_stream_id()
    }

    pub(crate) fn next_clipboard_id(&self) -> u64 {
        self.next_clipboard_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Sends a one-way [`CollabControl`] message over the bounded outbound queue.
    pub async fn send_control(&self, message: CollabControl) -> Result<(), IpcError> {
        if !self.is_open() {
            return Err(closed_err());
        }
        let frame = IpcFrame::Control(ControlMessage::CollabMessage { message });
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(closed_err()),
            res = tokio::time::timeout(WRITE_TIMEOUT, self.outbound_tx.send(frame)) => {
                match res {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(_)) => {
                        self.close_for_control_error("outbound_closed");
                        Err(closed_err())
                    }
                    Err(_) => {
                        self.close_for_control_error("outbound_control_timeout");
                        Err(IpcError::Timeout("Conn #3 outbound control queue"))
                    }
                }
            }
        }
    }

    /// Best-effort non-blocking control notification for replaceable signals.
    pub fn try_send_control(&self, message: CollabControl) -> Result<(), IpcError> {
        if !self.is_open() {
            return Err(closed_err());
        }
        self.outbound_tx
            .try_send(IpcFrame::Control(ControlMessage::CollabMessage { message }))
            .map_err(|_| closed_err())
    }

    #[cfg(any(windows, test))]
    pub(crate) fn set_drag_edge(
        &self,
        edge: Option<(crate::desktop_input::Point, crate::desktop_input::Point)>,
    ) {
        if self.is_open() {
            *self.shared.desired_drag_edge.lock().unwrap() = Some(match edge {
                Some((cursor, delta)) => CollabControl::DragArmEdge { cursor, delta },
                None => CollabControl::DragClearEdge,
            });
            self.shared.drag_edge_notify.notify_one();
        }
    }

    /// Reliable non-blocking enqueue for RPC replies and lifecycle cleanup
    /// notifications from synchronous or Drop paths. If the bounded queue
    /// cannot accept the message, fail the connection and wake every waiter.
    /// Do not spawn overflow sends: they can reorder lifecycle events and
    /// accumulate without bound while a client is stalled.
    pub(crate) fn send_control_reliable(&self, message: CollabControl) -> bool {
        if !self.is_open() {
            return false;
        }
        let frame = IpcFrame::Control(ControlMessage::CollabMessage { message });
        match self.outbound_tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.close_for_control_error("outbound_closed");
                false
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.close_for_control_error("outbound_control_queue_full");
                false
            }
        }
    }

    fn send_control_on_drop(&self, message: CollabControl) {
        let _ = self.send_control_reliable(message);
    }

    /// Sends an RPC request and awaits the matching `req_id` response, enforcing
    /// `COLLAB_MAX_INFLIGHT_RPCS` and failing immediately on disconnect or timeout.
    pub async fn call<F>(
        &self,
        build_request: F,
        timeout: Duration,
    ) -> Result<CollabControl, IpcError>
    where
        F: FnOnce(u64) -> CollabControl,
    {
        if !self.is_open() {
            return Err(closed_err());
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let _permit = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(closed_err()),
            res = tokio::time::timeout_at(deadline, self.rpc_permits.acquire()) => {
                match res {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => return Err(closed_err()),
                    Err(_) => return Err(IpcError::Timeout("collab RPC concurrency permit")),
                }
            }
        };

        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .shared
                .pending_rpcs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !self.is_open() {
                return Err(closed_err());
            }
            map.insert(req_id, tx);
        }

        struct PendingGuard<'a> {
            shared: &'a ConnSharedState,
            req_id: u64,
        }
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                self.shared
                    .pending_rpcs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.req_id);
            }
        }
        let _guard = PendingGuard {
            shared: &self.shared,
            req_id,
        };

        let message = build_request(req_id);
        let frame = IpcFrame::Control(ControlMessage::CollabMessage { message });
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(closed_err()),
            res = tokio::time::timeout_at(deadline, self.outbound_tx.send(frame)) => {
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return Err(closed_err()),
                    Err(_) => return Err(IpcError::Timeout("collab RPC outbound send")),
                }
            }
        }

        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(closed_err()),
            res = tokio::time::timeout_at(deadline, rx) => {
                match res {
                    Ok(Ok(reply)) => reply.map(PendingReply::adopt),
                    Ok(Err(_)) => Err(closed_err()),
                    Err(_) => Err(IpcError::Timeout("collab RPC reply")),
                }
            }
        }
    }

    /// Registers a bounded (`COLLAB_WINDOW_CHUNKS = 8`) incoming bulk stream
    /// receiver before issuing the RPC that tells the peer to start streaming.
    pub fn register_incoming_stream(
        self: &Arc<Self>,
        stream_id: u64,
        channel: BinaryChannelKind,
        subkind: u8,
    ) -> Result<IncomingCollabStream, IpcError> {
        let (tx, rx) = mpsc::channel(COLLAB_WINDOW_CHUNKS as usize);
        let terminal = Arc::new(Mutex::new(None));
        {
            let mut map = self
                .shared
                .incoming_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !self.is_open() {
                return Err(closed_err());
            }
            if map.contains_key(&stream_id) {
                return Err(IpcError::ProtocolViolation(format!(
                    "duplicate incoming collab stream_id {stream_id}"
                )));
            }
            map.insert(
                stream_id,
                IncomingStreamSink {
                    tx,
                    expected_channel: channel,
                    expected_subkind: subkind,
                    terminal: Arc::clone(&terminal),
                },
            );
        }
        Ok(IncomingCollabStream {
            conn: Arc::clone(self),
            stream_id,
            rx,
            terminal,
            finished: false,
        })
    }

    /// Opens a credit-controlled outgoing bulk stream (`COLLAB_WINDOW_CHUNKS = 8` initial credits).
    pub fn open_outgoing_stream(
        self: &Arc<Self>,
        stream_id: u64,
        channel: BinaryChannelKind,
        subkind: u8,
    ) -> Result<OutgoingCollabStream, IpcError> {
        let state = Arc::new(OutgoingStreamState {
            credits: Arc::new(Semaphore::new(COLLAB_WINDOW_CHUNKS as usize)),
            cancel: self.cancel.child_token(),
        });
        {
            let mut map = self
                .shared
                .outgoing_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !self.is_open() {
                return Err(closed_err());
            }
            if map.contains_key(&stream_id) {
                return Err(IpcError::ProtocolViolation(format!(
                    "duplicate outgoing collab stream_id {stream_id}"
                )));
            }
            map.insert(stream_id, Arc::clone(&state));
        }
        Ok(OutgoingCollabStream {
            conn: Arc::clone(self),
            stream_id,
            channel,
            subkind,
            state,
            finished: false,
            terminal_error: Some("sender_dropped".to_owned()),
        })
    }

    fn close_for_control_error(&self, reason: &'static str) {
        self.shared.record_terminal_reason(reason);
        self.close(reason);
    }

    /// Requests immediate teardown of this connection.
    pub fn close(&self, reason: &str) {
        let _ = self
            .outbound_tx
            .try_send(IpcFrame::Control(ControlMessage::Shutdown {
                reason: Some(reason.to_owned()),
            }));
        self.cancel.cancel();
        self.shared.fail_all_pending(reason);
    }
}

/// Credit-replenishing receiver for one incoming Conn #3 bulk stream.
pub struct IncomingCollabStream {
    conn: Arc<CollabConn>,
    stream_id: u64,
    rx: mpsc::Receiver<Result<RoutedChunk, IpcError>>,
    terminal: Arc<Mutex<Option<IpcError>>>,
    finished: bool,
}

impl IncomingCollabStream {
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }

    /// Reads the next chunk (`Ok(Some(packet))`), clean EOF (`Ok(None)`), or error.
    /// Records returned credit synchronously before yielding the chunk.
    pub async fn next_chunk(&mut self) -> Result<Option<CollabChunkPacket>, IpcError> {
        Ok(self
            .next_owned_chunk()
            .await?
            .map(|(offset_or_seq, body)| CollabChunkPacket {
                offset_or_seq,
                payload: body.payload().to_vec(),
            }))
    }

    pub(crate) async fn next_owned_chunk(&mut self) -> Result<Option<RoutedChunk>, IpcError> {
        if self.finished {
            return Ok(None);
        }
        let item = tokio::select! {
            biased;
            _ = self.conn.cancel.cancelled() => {
                self.finished = true;
                return Err(closed_err());
            }
            item = self.rx.recv() => item,
        };
        match item {
            Some(Ok(packet)) => {
                self.conn.shared.add_credit(self.stream_id, 1);
                Ok(Some(packet))
            }
            Some(Err(err)) => {
                self.finished = true;
                Err(err)
            }
            None => {
                self.finished = true;
                match self
                    .terminal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    Some(err) => Err(err),
                    None => Ok(None),
                }
            }
        }
    }

    /// Explicitly cancels the stream and notifies the sender.
    pub fn cancel(mut self, reason: &str) {
        self.finished = true;
        self.conn
            .shared
            .incoming_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.stream_id);
        self.conn.send_control_on_drop(CollabControl::StreamCancel {
            stream_id: self.stream_id,
            reason: reason.to_owned(),
        });
    }
}

impl Drop for IncomingCollabStream {
    fn drop(&mut self) {
        self.conn.shared.remove_credit(self.stream_id);
        self.conn
            .shared
            .incoming_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.stream_id);
        if !self.finished && self.conn.is_open() {
            self.conn.send_control_on_drop(CollabControl::StreamCancel {
                stream_id: self.stream_id,
                reason: "receiver_dropped".to_owned(),
            });
        }
    }
}

/// Credit-controlled sender for one outgoing Conn #3 bulk stream.
pub struct OutgoingCollabStream {
    conn: Arc<CollabConn>,
    stream_id: u64,
    channel: BinaryChannelKind,
    subkind: u8,
    state: Arc<OutgoingStreamState>,
    finished: bool,
    terminal_error: Option<String>,
}

impl OutgoingCollabStream {
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancel.is_cancelled() || !self.conn.is_open()
    }

    /// Waits for 1 credit in the 8-chunk window and transmits a single chunk (`<= 256 KiB`).
    pub async fn send_chunk(&self, offset_or_seq: u64, payload: &[u8]) -> Result<(), IpcError> {
        if payload.len() > COLLAB_CHUNK_MAX_PAYLOAD {
            return Err(IpcError::FrameTooLarge {
                size: payload.len(),
                limit: COLLAB_CHUNK_MAX_PAYLOAD,
            });
        }
        loop {
            let outbound = tokio::select! {
                biased;
                _ = self.state.cancel.cancelled() => return Err(closed_err()),
                res = self.conn.outbound_tx.reserve() => res.map_err(|_| closed_err())?,
            };
            match self.state.credits.try_acquire() {
                Ok(credit) => {
                    // Never retain an encoded copy while waiting for credit or a slot.
                    let header = CollabChunkHeader {
                        subkind: self.subkind,
                        stream_id: self.stream_id,
                        offset_or_seq,
                    };
                    outbound.send(IpcFrame::Binary(BinaryFrame {
                        channel: self.channel,
                        payload: header.encode(payload)?,
                    }));
                    credit.forget();
                    return Ok(());
                }
                Err(tokio::sync::TryAcquireError::Closed) => return Err(closed_err()),
                Err(tokio::sync::TryAcquireError::NoPermits) => {
                    // A credit-starved stream must not occupy an outbound slot
                    // needed by unrelated control frames or other streams.
                    drop(outbound);
                    let credit = tokio::select! {
                        biased;
                        _ = self.state.cancel.cancelled() => return Err(closed_err()),
                        res = self.state.credits.acquire() => res.map_err(|_| closed_err())?,
                    };
                    drop(credit);
                }
            }
        }
    }

    /// Streams an entire slice in `<= 256 KiB` chunks and closes with `StreamEnd`.
    pub async fn send_all_bytes(self, bytes: &[u8]) -> Result<(), IpcError> {
        let mut offset = 0u64;
        for chunk in bytes.chunks(COLLAB_CHUNK_MAX_PAYLOAD) {
            if let Err(err) = self.send_chunk(offset, chunk).await {
                let _ = self.finish(Some(err.to_string())).await;
                return Err(err);
            }
            offset += chunk.len() as u64;
        }
        self.finish(None).await
    }

    /// Terminates the stream cleanly (`error: None`) or with an error string.
    pub async fn finish(mut self, error: Option<String>) -> Result<(), IpcError> {
        self.terminal_error = error;
        let permit = tokio::select! {
            biased;
            _ = self.state.cancel.cancelled() => return Err(closed_err()),
            res = self.conn.outbound_tx.reserve() => res.map_err(|_| closed_err())?,
        };
        permit.send(IpcFrame::Control(ControlMessage::CollabMessage {
            message: CollabControl::StreamEnd {
                stream_id: self.stream_id,
                error: self.terminal_error.take(),
            },
        }));
        self.finished = true;
        Ok(())
    }

    /// Terminates the stream cleanly (`error: None`).
    pub async fn finish_ok(self) -> Result<(), IpcError> {
        self.finish(None).await
    }

    /// Terminates the stream with an error string.
    pub async fn finish_err(self, error: impl Into<String>) -> Result<(), IpcError> {
        self.finish(Some(error.into())).await
    }

    #[cfg(any(windows, test))]
    pub(crate) fn reject(mut self, error: String) {
        self.terminal_error = Some(error);
    }
}

impl Drop for OutgoingCollabStream {
    fn drop(&mut self) {
        self.conn
            .shared
            .outgoing_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.stream_id);
        if !self.finished && self.conn.is_open() {
            self.conn.send_control_on_drop(CollabControl::StreamEnd {
                stream_id: self.stream_id,
                error: self.terminal_error.take(),
            });
        }
    }
}

async fn run_writer_loop<W>(
    mut writer: W,
    mut outbound_rx: mpsc::Receiver<IpcFrame>,
    shared: Arc<ConnSharedState>,
    cancel: CancellationToken,
) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            frame = outbound_rx.recv() => match frame {
                Some(f) => f,
                None => return Ok(()),
            },
            notification = async { shared.notifications.as_ref().unwrap().next().await }, if shared.notifications.is_some() => {
                let Some(message) = notification else { continue };
                IpcFrame::Control(ControlMessage::CollabMessage { message })
            },
            _ = shared.credit_notify.notified() => match shared.take_credit() {
                Some(message) => IpcFrame::Control(ControlMessage::CollabMessage { message }),
                None => continue,
            },
            _ = shared.drag_edge_notify.notified() => {
                let Some(message) = shared.desired_drag_edge.lock().unwrap().take() else {
                    continue;
                };
                IpcFrame::Control(ControlMessage::CollabMessage { message })
            },
        };
        let res = write_frame_with_timeout(&mut writer, &frame, WRITE_TIMEOUT).await;
        if let Err(err) = res {
            warn!(error = %err, "Conn #3 writer failed/timed out; tearing down");
            return Err(err);
        }
    }
}

async fn run_reader_loop<R>(
    mut read_half: R,
    reader: &mut FrameReader,
    outbound_tx: mpsc::Sender<IpcFrame>,
    inbox_tx: mpsc::Sender<CollabControl>,
    shared: Arc<ConnSharedState>,
    cancel: CancellationToken,
) -> Result<(), IpcError>
where
    R: AsyncRead + Unpin,
{
    loop {
        let frame = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            res = reader.read_owned_frame(&mut read_half) => match res {
                Ok(frame) => frame,
                Err(IpcError::Io(err))
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    return Ok(());
                }
                Err(err) => return Err(err),
            },
        };

        match frame {
            OwnedFrame::Control(ControlMessage::Ping { seq }) => {
                let _ = outbound_tx.try_send(IpcFrame::Control(ControlMessage::Pong { seq }));
            }
            OwnedFrame::Control(ControlMessage::Pong { .. }) => {}
            OwnedFrame::Control(ControlMessage::Shutdown { reason }) => {
                debug!(?reason, "Conn #3 received Shutdown");
                return Ok(());
            }
            OwnedFrame::Control(ControlMessage::CollabMessage { message }) => {
                if let Some(req_id) = message.response_req_id() {
                    let waiter = shared
                        .pending_rpcs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&req_id);
                    let reply = PendingReply {
                        message: Some(message),
                        outbound: outbound_tx.clone(),
                        cancel: cancel.clone(),
                    };
                    if let Some(tx) = waiter {
                        let _ = tx.send(Ok(reply));
                    }
                    continue;
                }

                match message {
                    CollabControl::Notification {
                        bridge_id,
                        bridge_generation,
                        payload,
                    } => {
                        if let Some(lane) = shared.notifications.as_ref() {
                            lane.accept(bridge_id, bridge_generation, payload);
                        }
                    }
                    CollabControl::StreamCredit { stream_id, chunks } => {
                        let grant = chunks.min(COLLAB_WINDOW_CHUNKS);
                        if grant > 0 {
                            let outgoing = shared
                                .outgoing_streams
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&stream_id)
                                .cloned();
                            if let Some(st) = outgoing {
                                let avail = st.credits.available_permits();
                                let cap = (COLLAB_WINDOW_CHUNKS as usize) * 2;
                                let allowed = cap.saturating_sub(avail).min(grant as usize);
                                if allowed > 0 {
                                    st.credits.add_permits(allowed);
                                }
                            }
                        }
                    }
                    CollabControl::StreamEnd { stream_id, error } => {
                        let sink = shared
                            .incoming_streams
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&stream_id);
                        if let Some(sink) = sink {
                            if let Some(err_msg) = error {
                                *sink.terminal.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(IpcError::ProtocolViolation(err_msg));
                            }
                            // Dropping the sender closes the data channel after queued chunks.
                        }
                    }
                    CollabControl::StreamCancel { stream_id, .. } => {
                        let outgoing = shared
                            .outgoing_streams
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&stream_id);
                        if let Some(st) = outgoing {
                            st.cancel.cancel();
                        }
                    }
                    other => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Ok(()),
                            res = inbox_tx.send(other) => {
                                if res.is_err() {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
            OwnedFrame::Binary(bin)
                if matches!(
                    bin.channel,
                    BinaryChannelKind::ClipboardChunk | BinaryChannelKind::FileChunk
                ) =>
            {
                let (header, bin) = CollabChunkHeader::decode_owned(bin)?;
                let target = {
                    let map = shared
                        .incoming_streams
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    map.get(&header.stream_id).map(|sink| {
                        (
                            sink.tx.clone(),
                            sink.expected_channel,
                            sink.expected_subkind,
                        )
                    })
                };
                if let Some((tx, expected_channel, expected_subkind)) = target {
                    if expected_channel != bin.channel || expected_subkind != header.subkind {
                        let reason = format!(
                            "collab stream {} channel/subkind mismatch: expected ({:?}, {}), got ({:?}, {})",
                            header.stream_id,
                            expected_channel,
                            expected_subkind,
                            bin.channel,
                            header.subkind
                        );
                        let _ = outbound_tx.try_send(IpcFrame::Control(ControlMessage::Shutdown {
                            reason: Some(reason.clone()),
                        }));
                        return Err(IpcError::ProtocolViolation(reason));
                    }
                    let packet = (header.offset_or_seq, bin);
                    let cancel_reason = match tx.try_send(Ok(packet)) {
                        Ok(()) => None,
                        Err(mpsc::error::TrySendError::Closed(_)) => Some("receiver_closed"),
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            let sink = shared
                                .incoming_streams
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&header.stream_id);
                            if let Some(sink) = sink {
                                *sink.terminal.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(IpcError::ProtocolViolation(
                                        "collab stream exceeded its receive window".to_owned(),
                                    ));
                            }
                            Some("receive_window_exceeded")
                        }
                    };
                    if let Some(reason) = cancel_reason {
                        outbound_tx
                            .try_send(IpcFrame::Control(ControlMessage::CollabMessage {
                                message: CollabControl::StreamCancel {
                                    stream_id: header.stream_id,
                                    reason: reason.into(),
                                },
                            }))
                            .map_err(|_| {
                                std::io::Error::other(
                                    "Conn #3 could not enqueue stream cancellation",
                                )
                            })?;
                    }
                } else {
                    // Late chunk after receiver cancelled/dropped: ignore cleanly.
                    debug!(
                        stream_id = header.stream_id,
                        "dropping chunk for closed collab stream"
                    );
                }
            }
            _ => {
                let reason = "disallowed frame on PipeRole::UserCollab connection".to_owned();
                let _ = outbound_tx.try_send(IpcFrame::Control(ControlMessage::Shutdown {
                    reason: Some(reason.clone()),
                }));
                return Err(IpcError::ProtocolViolation(reason));
            }
        }
    }
}

/// Active Conn #3 bridge attachment snapshot exposed to Service subsystems
/// (`ServiceClipboardHost`, `CompanionDesktopDragHost`, and T5-B file backend).
#[derive(Clone)]
pub struct CollabAttachment {
    pub bridge_id: u64,
    pub pid: u32,
    pub session_id: u32,
    pub companion_generation: u64,
    pub conn: Arc<CollabConn>,
}

/// Synchronous lifecycle + message dispatch hook registered on [`CollabHub`] by
/// Service subsystems (`ServiceClipboardHost`, `CompanionDesktopDragHost`, etc.).
pub trait CollabSubsystemHandler: Send + Sync {
    /// Protocol capabilities provided by this registered handler.
    fn capabilities(&self) -> &'static [&'static str] {
        &[]
    }

    /// Drag handlers attach only after the user STA reports readiness. Clipboard handlers
    /// also receive the same attachment when backend readiness changes.
    fn on_attach(&self, attachment: &CollabAttachment);
    /// Invoked immediately when `bridge_id` detaches (generation-fenced).
    fn on_detach(&self, bridge_id: u64, reason: &str);
    /// Handles an incoming [`CollabControl`] message if owned by this subsystem.
    /// Returns `true` if handled.
    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool;
}

struct ActiveCollabBridge {
    attachment: CollabAttachment,
    cancel: CancellationToken,
    clipboard: ClipboardBackendState,
    drag_ready: bool,
}

enum ClipboardBackendState {
    Unavailable,
    Ready(CollabControl),
}

#[derive(Default)]
struct CollabHubState {
    highest_bridge_id: u64,
    active: Option<ActiveCollabBridge>,
    handlers: Vec<Arc<dyn CollabSubsystemHandler>>,
}

/// Launch mode for the Session-N Medium-IL `UserCompanion` process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompanionLaunchMode {
    /// Background system-tray resident companion (`--tray`), never popping the main window.
    Tray,
    /// Interactive desktop launch opening the main NSH window.
    Interactive,
}

/// Builds the Windows command line for launching `MioCube-Onboarding.exe` in
/// either tray-resident or interactive mode.
pub fn companion_launch_command_line(
    exe_path: &std::path::Path,
    mode: CompanionLaunchMode,
) -> String {
    let raw = exe_path.to_string_lossy();
    let mut quoted = String::with_capacity(raw.len() + 12);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in raw.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    quoted.push('\\');
                }
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    quoted.push('\\');
                }
                backslashes = 0;
                quoted.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        quoted.push('\\');
    }
    quoted.push('"');
    if matches!(mode, CompanionLaunchMode::Tray) {
        quoted.push_str(" --tray");
    }
    quoted
}

/// Returns true only when the current process is the real Windows Session-0
/// `MioCube-Onboarding.exe --service` host (never unit tests, CLI, or standalone).
#[cfg(any(windows, test))]
pub(crate) fn is_service_host_process(
    exe_name: Option<&str>,
    args: &[String],
    in_session_zero: bool,
) -> bool {
    in_session_zero
        && exe_name.is_some_and(|name| name.eq_ignore_ascii_case("MioCube-Onboarding.exe"))
        && args.iter().any(|arg| arg == "--service")
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryDecision {
    WaitAttached,
    SkipSuspended,
    SkipNoActiveSession,
    Backoff(Duration),
    LaunchNow { session_id: u32 },
}

/// Deterministic backoff & eligibility policy for Session-0 automatic
/// Session-N Medium-IL `UserCompanion --tray` recovery.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, Default)]
pub(crate) struct CompanionRecoveryPolicy {
    last_session: Option<u32>,
    consecutive_failures: u32,
}

#[cfg(any(windows, test))]
impl CompanionRecoveryPolicy {
    const BASE_BACKOFF_SECS: u64 = 10;
    const MAX_BACKOFF_SECS: u64 = 300;

    pub(crate) fn evaluate(
        &mut self,
        attached: bool,
        suspended_by_tray_quit: bool,
        active_session: Option<u32>,
        backoff_remaining: Duration,
    ) -> RecoveryDecision {
        if attached {
            self.consecutive_failures = 0;
            self.last_session = active_session;
            return RecoveryDecision::WaitAttached;
        }
        if suspended_by_tray_quit {
            return RecoveryDecision::SkipSuspended;
        }
        let Some(session_id) = active_session.filter(|&sid| sid != 0 && sid != u32::MAX) else {
            self.last_session = None;
            return RecoveryDecision::SkipNoActiveSession;
        };
        if self.last_session != Some(session_id) {
            self.last_session = Some(session_id);
            self.consecutive_failures = 0;
            return RecoveryDecision::LaunchNow { session_id };
        }
        if !backoff_remaining.is_zero() {
            return RecoveryDecision::Backoff(backoff_remaining);
        }
        RecoveryDecision::LaunchNow { session_id }
    }

    pub(crate) fn record_attempt_failed(&mut self) -> Duration {
        let exp = self.consecutive_failures.min(5);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let secs = Self::BASE_BACKOFF_SECS
            .saturating_mul(1u64 << exp)
            .min(Self::MAX_BACKOFF_SECS);
        Duration::from_secs(secs)
    }

    pub(crate) fn record_attached(&mut self) {
        self.consecutive_failures = 0;
    }
}

#[cfg(windows)]
mod companion_launcher {
    use super::{
        CollabAttachment, CompanionLaunchMode, CompanionRecoveryPolicy, RecoveryDecision,
        companion_launch_command_line, is_service_host_process,
    };
    use std::{
        ffi::c_void,
        io,
        os::windows::ffi::OsStrExt,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };
    use tokio::sync::watch;
    use tracing::{debug, info, warn};
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE},
            Security::{
                DuplicateTokenEx, SecurityImpersonation, TOKEN_ACCESS_MASK, TokenPrimary,
            },
            System::{
                RemoteDesktop::{
                    ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW,
                    WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId,
                    WTSQueryUserToken,
                },
                SystemServices::MAXIMUM_ALLOWED,
                Threading::{
                    CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION,
                    STARTUPINFOW,
                },
            },
        },
        core::{PCWSTR, PWSTR},
    };
    use windows_sys::Win32::{
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
            TOKEN_LINKED_TOKEN, TOKEN_MANDATORY_LABEL, TokenElevation, TokenIntegrityLevel,
            TokenLinkedToken,
        },
        System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
    };

    const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
    const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
    const INITIAL_ATTACH_GRACE: Duration = Duration::from_secs(2);
    const CONNECT_WAIT_BUDGET: Duration = Duration::from_secs(15);
    const IDLE_SESSION_POLL: Duration = Duration::from_secs(5);
    const SUSPENDED_POLL: Duration = Duration::from_secs(10);

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned Win32 kernel handle.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct WtsMemGuard(*mut c_void);

    impl Drop for WtsMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `WTSEnumerateSessionsW`.
                unsafe { WTSFreeMemory(self.0) };
            }
        }
    }

    struct EnvBlockGuard(*mut c_void);

    impl Drop for EnvBlockGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `CreateEnvironmentBlock`.
                unsafe {
                    let _ = DestroyEnvironmentBlock(self.0);
                }
            }
        }
    }

    fn encode_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn is_session_zero() -> bool {
        let mut session_id = 0u32;
        // SAFETY: queries the current process's WTS session ID.
        unsafe {
            ProcessIdToSessionId(std::process::id(), &mut session_id).is_ok() && session_id == 0
        }
    }

    pub(super) fn service_host_exe_for_auto_recovery() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let exe_name = exe.file_name().and_then(|n| n.to_str());
        let args: Vec<String> = std::env::args().collect();
        if is_service_host_process(exe_name, &args, is_session_zero()) {
            Some(exe)
        } else {
            None
        }
    }

    fn acquire_active_user_session_token() -> io::Result<(u32, HandleGuard)> {
        // 1. Prefer the active interactive console session.
        // SAFETY: `WTSGetActiveConsoleSessionId` takes no arguments.
        let console_sid = unsafe { WTSGetActiveConsoleSessionId() };
        if console_sid != 0 && console_sid != u32::MAX {
            let mut raw_token = HANDLE::default();
            // SAFETY: `WTSQueryUserToken` writes an owned token handle on success.
            if unsafe { WTSQueryUserToken(console_sid, &mut raw_token).is_ok() }
                && !raw_token.is_invalid()
            {
                return Ok((console_sid, HandleGuard(raw_token)));
            }
        }

        // 2. Fallback: first WTSActive non-Session-0 user session with a live user token.
        let mut sessions_ptr: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: `WTSEnumerateSessionsW` allocates `sessions_ptr` freed by `WtsMemGuard`.
        if unsafe {
            WTSEnumerateSessionsW(
                Some(WTS_CURRENT_SERVER_HANDLE),
                0,
                1,
                &mut sessions_ptr,
                &mut count,
            )
            .is_ok()
        } && !sessions_ptr.is_null()
        {
            let _mem = WtsMemGuard(sessions_ptr.cast::<c_void>());
            // SAFETY: `sessions_ptr` points to `count` valid `WTS_SESSION_INFOW` entries.
            let sessions = unsafe { std::slice::from_raw_parts(sessions_ptr, count as usize) };
            for session in sessions {
                if session.SessionId == 0 || session.State != WTSActive {
                    continue;
                }
                let mut raw_token = HANDLE::default();
                // SAFETY: `WTSQueryUserToken` writes an owned token handle on success.
                if unsafe { WTSQueryUserToken(session.SessionId, &mut raw_token).is_ok() }
                    && !raw_token.is_invalid()
                {
                    return Ok((session.SessionId, HandleGuard(raw_token)));
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no active logged-in interactive Windows user session",
        ))
    }

    fn probe_active_console_session() -> Option<u32> {
        acquire_active_user_session_token().ok().map(|(sid, _)| sid)
    }

    fn token_is_elevated(token: HANDLE) -> io::Result<bool> {
        let mut elevation = TOKEN_ELEVATION::default();
        let mut needed = 0u32;
        // SAFETY: `elevation` is a writable `TOKEN_ELEVATION` struct.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                (&raw mut elevation).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(elevation.TokenIsElevated != 0)
    }

    fn token_is_medium_integrity(token: HANDLE) -> bool {
        let mut bytes = [0usize; 64];
        let mut len = 0u32;
        // SAFETY: `bytes` is aligned and large enough for a mandatory integrity SID label.
        unsafe {
            let ok = GetTokenInformation(
                token.0,
                TokenIntegrityLevel,
                bytes.as_mut_ptr().cast(),
                std::mem::size_of_val(&bytes) as u32,
                &mut len,
            );
            if ok == 0 {
                return false;
            }
            let sid = (*bytes.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
            if sid.is_null() {
                return false;
            }
            let count = *GetSidSubAuthorityCount(sid);
            count > 0
                && (SECURITY_MANDATORY_MEDIUM_RID..SECURITY_MANDATORY_HIGH_RID)
                    .contains(&*GetSidSubAuthority(sid, u32::from(count - 1)))
        }
    }

    fn resolve_medium_il_primary_token(user_token: HandleGuard) -> io::Result<HandleGuard> {
        let candidate = if token_is_elevated(user_token.0)? {
            let mut linked = TOKEN_LINKED_TOKEN {
                LinkedToken: std::ptr::null_mut(),
            };
            let mut needed = 0u32;
            // SAFETY: queries the UAC-filtered non-elevated linked token if one exists.
            let ok = unsafe {
                GetTokenInformation(
                    user_token.0.0,
                    TokenLinkedToken,
                    (&raw mut linked).cast(),
                    size_of::<TOKEN_LINKED_TOKEN>() as u32,
                    &mut needed,
                )
            };
            if ok == 0 || linked.LinkedToken.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to launch elevated UserCompanion without a filtered Medium-IL token",
                ));
            }
            HandleGuard(HANDLE(linked.LinkedToken))
        } else {
            user_token
        };

        if token_is_elevated(candidate.0)? || !token_is_medium_integrity(candidate.0) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to launch non-Medium-IL UserCompanion",
            ));
        }

        let mut primary_raw = HANDLE::default();
        // SAFETY: duplicates the verified Medium-IL user token into a primary token.
        unsafe {
            DuplicateTokenEx(
                candidate.0,
                TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary_raw,
            )
        }
        .map_err(|err| io::Error::other(format!("DuplicateTokenEx(TokenPrimary) failed: {err}")))?;
        Ok(HandleGuard(primary_raw))
    }

    /// Launches `MioCube-Onboarding.exe` (`--tray` or interactive) inside the
    /// active logged-in interactive Windows user session strictly at Medium
    /// Integrity Level using `WTSQueryUserToken` (never the `SYSTEM` token).
    ///
    /// Returns `Err(ErrorKind::NotFound)` when no interactive user is logged in.
    pub fn launch_user_companion_in_active_session(
        exe_path: &Path,
        mode: CompanionLaunchMode,
    ) -> io::Result<u32> {
        let (session_id, user_token) = acquire_active_user_session_token()?;
        let primary_token = resolve_medium_il_primary_token(user_token)?;

        let mut env_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: builds the target user's clean environment block without inheriting SYSTEM env.
        if unsafe { CreateEnvironmentBlock(&mut env_ptr, primary_token.0.0, 0) } == 0
            || env_ptr.is_null()
        {
            return Err(io::Error::other(format!(
                "CreateEnvironmentBlock(session={session_id}) failed: {}",
                io::Error::last_os_error()
            )));
        }
        let env_block = EnvBlockGuard(env_ptr);

        let exe_wide: Vec<u16> = exe_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut cmdline_wide = encode_wide(&companion_launch_command_line(exe_path, mode));
        let cwd_wide: Vec<u16> = exe_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut desktop_wide = encode_wide(r"winsta0\default");

        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
            ..Default::default()
        };
        let mut process_info = PROCESS_INFORMATION::default();
        // SAFETY: all wide buffers and handles remain live for the duration of `CreateProcessAsUserW`.
        unsafe {
            CreateProcessAsUserW(
                Some(primary_token.0),
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(cmdline_wide.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_UNICODE_ENVIRONMENT,
                Some(env_block.0 as *const c_void),
                PCWSTR(cwd_wide.as_ptr()),
                &startup,
                &mut process_info,
            )
        }
        .map_err(|err| {
            io::Error::other(format!(
                "CreateProcessAsUserW(UserCompanion, session={session_id}) failed: {err}"
            ))
        })?;

        let pid = process_info.dwProcessId;
        let _thread = HandleGuard(process_info.hThread);
        let _process = HandleGuard(process_info.hProcess);
        info!(
            pid,
            session_id,
            ?mode,
            "launched Medium-IL UserCompanion in active user session"
        );
        Ok(pid)
    }

    pub(super) async fn companion_recovery_loop(
        exe_path: PathBuf,
        mut attachment_rx: watch::Receiver<Option<CollabAttachment>>,
        notifications_suspended: Arc<AtomicBool>,
    ) {
        let mut policy = CompanionRecoveryPolicy::default();
        let mut next_retry_at: Option<Instant> = None;

        // Give logon autostart (`HKLM\...\Run\MioCube`) or the installer a brief
        // head start to attach Conn #3 before Session 0 spawns a recovery `--tray`.
        tokio::select! {
            res = attachment_rx.changed() => {
                if res.is_err() {
                    return;
                }
            }
            _ = tokio::time::sleep(INITIAL_ATTACH_GRACE) => {}
        }

        loop {
            let attached = attachment_rx.borrow_and_update().is_some();
            let suspended = notifications_suspended.load(Ordering::Acquire);
            let active_session = if attached || suspended {
                None
            } else {
                tokio::task::spawn_blocking(probe_active_console_session)
                    .await
                    .ok()
                    .flatten()
            };
            let backoff_remaining = next_retry_at
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::ZERO);

            match policy.evaluate(attached, suspended, active_session, backoff_remaining) {
                RecoveryDecision::WaitAttached => {
                    next_retry_at = None;
                    if attachment_rx.changed().await.is_err() {
                        return;
                    }
                }
                RecoveryDecision::SkipSuspended => {
                    tokio::select! {
                        res = attachment_rx.changed() => {
                            if res.is_err() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(SUSPENDED_POLL) => {}
                    }
                }
                RecoveryDecision::SkipNoActiveSession => {
                    next_retry_at = None;
                    tokio::select! {
                        res = attachment_rx.changed() => {
                            if res.is_err() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(IDLE_SESSION_POLL) => {}
                    }
                }
                RecoveryDecision::Backoff(wait) => {
                    tokio::select! {
                        res = attachment_rx.changed() => {
                            if res.is_err() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(wait.min(IDLE_SESSION_POLL)) => {}
                    }
                }
                RecoveryDecision::LaunchNow { session_id } => {
                    let exe = exe_path.clone();
                    let launch_res = tokio::task::spawn_blocking(move || {
                        launch_user_companion_in_active_session(&exe, CompanionLaunchMode::Tray)
                    })
                    .await;
                    match launch_res {
                        Ok(Ok(pid)) => {
                            debug!(
                                pid,
                                session_id,
                                "waiting for recovered UserCompanion Conn #3 attachment"
                            );
                            let deadline = tokio::time::Instant::now() + CONNECT_WAIT_BUDGET;
                            let mut connected = attachment_rx.borrow_and_update().is_some();
                            while !connected {
                                match tokio::time::timeout_at(deadline, attachment_rx.changed())
                                    .await
                                {
                                    Ok(Ok(())) => {
                                        connected = attachment_rx.borrow_and_update().is_some();
                                    }
                                    Ok(Err(_)) => return,
                                    Err(_) => break,
                                }
                            }
                            if connected {
                                policy.record_attached();
                                next_retry_at = None;
                            } else {
                                let delay = policy.record_attempt_failed();
                                next_retry_at = Some(Instant::now() + delay);
                                warn!(
                                    session_id,
                                    retry_in_secs = delay.as_secs(),
                                    "recovered UserCompanion did not attach Conn #3 within budget"
                                );
                            }
                        }
                        Ok(Err(err)) if err.kind() == io::ErrorKind::NotFound => {
                            next_retry_at = None;
                            tokio::time::sleep(IDLE_SESSION_POLL).await;
                        }
                        Ok(Err(err)) => {
                            let delay = policy.record_attempt_failed();
                            next_retry_at = Some(Instant::now() + delay);
                            warn!(
                                session_id,
                                error = %err,
                                retry_in_secs = delay.as_secs(),
                                "failed to auto-launch Medium-IL UserCompanion"
                            );
                        }
                        Err(err) => {
                            let delay = policy.record_attempt_failed();
                            next_retry_at = Some(Instant::now() + delay);
                            warn!(
                                session_id,
                                error = %err,
                                retry_in_secs = delay.as_secs(),
                                "UserCompanion launcher task failed"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
pub use companion_launcher::launch_user_companion_in_active_session;

/// Service-side (Session 0) manager for the active Conn #3 (`PipeRole::UserCollab`)
/// bridge with generation-fenced attach/detach and `<= 2s` teardown.
pub struct CollabHub {
    notifications_suspended: Arc<AtomicBool>,
    #[cfg(windows)]
    recovery_started: AtomicBool,
    next_bridge_id: AtomicU64,
    state: Mutex<CollabHubState>,
    lifecycle: Mutex<()>,
    attachment_tx: watch::Sender<Option<CollabAttachment>>,
}

impl Default for CollabHub {
    fn default() -> Self {
        Self::new()
    }
}

impl CollabHub {
    pub fn new() -> Self {
        let (attachment_tx, _) = watch::channel(None);
        Self {
            notifications_suspended: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            recovery_started: AtomicBool::new(false),
            next_bridge_id: AtomicU64::new(1),
            state: Mutex::new(CollabHubState::default()),
            lifecycle: Mutex::new(()),
            attachment_tx,
        }
    }

    #[cfg(windows)]
    fn maybe_start_companion_recovery(&self) {
        if self.recovery_started.load(Ordering::Acquire) {
            return;
        }
        let Some(exe_path) = companion_launcher::service_host_exe_for_auto_recovery() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.recovery_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let rx = self.attachment_tx.subscribe();
        let suspended = Arc::clone(&self.notifications_suspended);
        handle.spawn(companion_launcher::companion_recovery_loop(
            exe_path, rx, suspended,
        ));
    }

    /// Registers a subsystem handler (`ServiceClipboardHost`, `CompanionDesktopDragHost`, etc.).
    /// If a Conn #3 bridge is already attached, immediately invokes `on_attach`.
    pub fn register_handler(&self, handler: Arc<dyn CollabSubsystemHandler>) {
        let provides_notifications = handler.capabilities().contains(&CAP_NOTIFICATIONS_V1);
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let current = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.handlers.push(Arc::clone(&handler));
            state
                .active
                .as_ref()
                .filter(|active| {
                    active.drag_ready || !handler.capabilities().contains(&CAP_FILE_DRAG_V1)
                })
                .map(|active| active.attachment.clone())
        };
        if let Some(attachment) = current {
            handler.on_attach(&attachment);
        }
        #[cfg(windows)]
        if provides_notifications {
            self.maybe_start_companion_recovery();
        }
        #[cfg(not(windows))]
        let _ = provides_notifications;
    }

    pub(crate) fn clipboard_snapshot(&self, bridge_id: u64) -> Option<CollabControl> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .active
            .as_ref()
            .filter(|active| active.attachment.bridge_id == bridge_id)
            .and_then(|active| match &active.clipboard {
                ClipboardBackendState::Ready(snapshot) if active.attachment.conn.is_open() => {
                    Some(snapshot.clone())
                }
                _ => None,
            })
    }

    pub(crate) fn unregister_handler(&self, handler: &dyn CollabSubsystemHandler) {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handlers
            .retain(|registered| !std::ptr::addr_eq(Arc::as_ptr(registered), handler));
    }

    fn dispatch_control(&self, conn: &Arc<CollabConn>, message: &CollabControl) -> bool {
        if let CollabControl::Extension {
            req_id: None,
            kind,
            payload_json,
        } = message
            && kind == DRAG_READINESS
        {
            let Ok(ready) = serde_json::from_str::<bool>(payload_json) else {
                return false;
            };
            let _lifecycle = self.lifecycle.lock().unwrap();
            let (attachment, handlers) = {
                let mut state = self.state.lock().unwrap();
                let Some(active) = &mut state.active else {
                    return false;
                };
                if active.attachment.bridge_id != conn.bridge_id()
                    || !conn.capabilities().iter().any(|c| c == CAP_FILE_DRAG_V1)
                {
                    return false;
                }
                if active.drag_ready == ready {
                    return true;
                }
                active.drag_ready = ready;
                (active.attachment.clone(), state.handlers.clone())
            };
            for handler in handlers {
                if handler.capabilities().contains(&CAP_FILE_DRAG_V1) {
                    if ready {
                        handler.on_attach(&attachment);
                    } else {
                        handler.on_detach(attachment.bridge_id, "drag_unavailable");
                    }
                }
            }
            return true;
        }
        let clipboard_state = matches!(
            message,
            CollabControl::ClipboardSnapshot { .. } | CollabControl::ClipboardUnavailable
        );
        // Replay and live delivery of the clipboard baseline must be ordered
        // when a host is registered after enabling clipboard on an open Conn #3.
        let _lifecycle =
            clipboard_state.then(|| self.lifecycle.lock().unwrap_or_else(|e| e.into_inner()));
        let (handlers, readiness_changed) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = state.active.as_mut() else {
                return false;
            };
            if active.attachment.bridge_id != conn.bridge_id() {
                return false;
            }
            let mut readiness_changed = None;
            if clipboard_state {
                if !conn
                    .capabilities()
                    .iter()
                    .any(|cap| cap == CAP_CLIPBOARD_V1)
                {
                    return false;
                }
                let was_ready = matches!(&active.clipboard, ClipboardBackendState::Ready(_));
                let ready = matches!(message, CollabControl::ClipboardSnapshot { .. });
                active.clipboard = if ready {
                    ClipboardBackendState::Ready(message.clone())
                } else {
                    ClipboardBackendState::Unavailable
                };
                if was_ready != ready {
                    readiness_changed = Some(active.attachment.clone());
                }
            }
            (state.handlers.clone(), readiness_changed)
        };
        if clipboard_state {
            for handler in handlers {
                if handler.capabilities().contains(&CAP_CLIPBOARD_V1) {
                    handler
                        .clone()
                        .handle_message(conn.bridge_id(), conn, message);
                    // Refresh clipboard capability observers (including when
                    // the relay is disabled). Do not reattach the drag host.
                    if let Some(attachment) = &readiness_changed {
                        handler.on_attach(attachment);
                    }
                }
            }
            return true;
        }
        handlers
            .into_iter()
            .any(|handler| handler.handle_message(conn.bridge_id(), conn, message))
    }

    /// Returns the currently attached Conn #3 bridge, if any.
    pub fn active(&self) -> Option<CollabAttachment> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .as_ref()
            .filter(|a| a.attachment.conn.is_open())
            .map(|a| a.attachment.clone())
    }

    /// True only when the active attachment negotiated clipboard and its STA
    /// supplied a baseline. Drag can remain attached while clipboard retries.
    pub fn clipboard_ready(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .active
            .as_ref()
            .is_some_and(|active| {
                active.attachment.conn.is_open()
                    && matches!(&active.clipboard, ClipboardBackendState::Ready(_))
            })
    }

    pub fn drag_ready(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .active
            .as_ref()
            .is_some_and(|active| active.drag_ready && active.attachment.conn.is_open())
    }

    /// Subscribes to attach/detach updates.
    pub fn subscribe(&self) -> watch::Receiver<Option<CollabAttachment>> {
        self.attachment_tx.subscribe()
    }

    fn attach(&self, attachment: CollabAttachment, cancel: CancellationToken) {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let (superseded, handlers) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() || attachment.bridge_id <= state.highest_bridge_id {
                cancel.cancel();
                attachment.conn.close("obsolete_collab_generation");
                return;
            }
            state.highest_bridge_id = attachment.bridge_id;
            let prev = state.active.replace(ActiveCollabBridge {
                attachment: attachment.clone(),
                cancel,
                clipboard: ClipboardBackendState::Unavailable,
                drag_ready: false,
            });
            let handlers = state.handlers.clone();
            self.attachment_tx.send_replace(Some(attachment.clone()));
            (prev, handlers)
        };

        if let Some(prev) = superseded {
            prev.cancel.cancel();
            prev.attachment.conn.close("superseded_by_new_collab");
            for h in &handlers {
                h.on_detach(prev.attachment.bridge_id, "superseded_by_new_collab");
            }
        }

        if self.notifications_suspended.load(Ordering::Acquire)
            && let Some(lane) = attachment.conn.notification_lane()
        {
            lane.stop();
        }
        for h in &handlers {
            if !h.capabilities().contains(&CAP_FILE_DRAG_V1) {
                h.on_attach(&attachment);
            }
        }
    }

    /// Generation-fenced detach: only tears down if `bridge_id` is still the
    /// active generation, guaranteeing a stale teardown never clobbers a fresh reattach.
    pub fn detach(&self, bridge_id: u64, reason: &str) -> bool {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let (removed, handlers) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_current = state
                .active
                .as_ref()
                .is_some_and(|a| a.attachment.bridge_id == bridge_id);
            if !is_current {
                return false;
            }
            let removed = state.active.take();
            let handlers = state.handlers.clone();
            self.attachment_tx.send_replace(None);
            (removed, handlers)
        };

        if let Some(active) = removed {
            active.cancel.cancel();
            active.attachment.conn.close(reason);
            for h in &handlers {
                h.on_detach(bridge_id, reason);
            }
            info!(bridge_id, %reason, "detached Conn #3 UserCollab bridge");
            true
        } else {
            false
        }
    }

    /// Serves one authenticated `PipeRole::UserCollab` connection after
    /// `complete_user_server_handshake` has verified `Hello` + active Conn #1.
    ///
    /// Binds `conn_cancel` to `shutdown`, `session_cancel`, and `companion_cancel`
    /// (the active Conn #1 token) so any of them triggers immediate `<= 2s` teardown.
    #[allow(clippy::too_many_arguments)]
    pub async fn serve_connection<S>(
        self: &Arc<Self>,
        mut stream: S,
        mut reader: FrameReader,
        client: ValidatedPipeClient,
        companion_generation: u64,
        shutdown: CancellationToken,
        session_cancel: CancellationToken,
        companion_cancel: CancellationToken,
    ) -> Result<(), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let conn_cancel = companion_cancel.child_token();
        let cancel_bridge = conn_cancel.clone();
        let watcher_shutdown = shutdown.clone();
        let watcher_session = session_cancel.clone();
        let watcher_task = tokio::spawn(async move {
            tokio::select! {
                _ = watcher_shutdown.cancelled() => cancel_bridge.cancel(),
                _ = watcher_session.cancelled() => cancel_bridge.cancel(),
                _ = cancel_bridge.cancelled() => {}
            }
        });

        let attach_frame = tokio::select! {
            biased;
            _ = conn_cancel.cancelled() => {
                watcher_task.abort();
                return Ok(());
            }
            res = tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_frame(&mut stream)) => {
                match res {
                    Ok(Ok(frame)) => frame,
                    Ok(Err(err)) => {
                        watcher_task.abort();
                        return Err(err);
                    }
                    Err(_) => {
                        watcher_task.abort();
                        return Err(IpcError::Timeout("UserCollab CollabAttach handshake"));
                    }
                }
            }
        };

        let capabilities = match attach_frame {
            IpcFrame::Control(ControlMessage::CollabAttach { capabilities }) => capabilities,
            other => {
                let reason = format!("expected CollabAttach on UserCollab, got {other:?}");
                let _ = write_control_with_timeout(
                    &mut stream,
                    &ControlMessage::Shutdown {
                        reason: Some(reason.clone()),
                    },
                    WRITE_TIMEOUT,
                )
                .await;
                watcher_task.abort();
                return Err(IpcError::ProtocolViolation(reason));
            }
        };

        let bridge_id = self
            .next_bridge_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("Conn #3 bridge generations exhausted");
        let negotiated_caps = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            capabilities
                .into_iter()
                .filter(|capability| {
                    state
                        .handlers
                        .iter()
                        .any(|handler| handler.capabilities().contains(&capability.as_str()))
                })
                .collect::<Vec<_>>()
        };
        let attached_msg = ControlMessage::CollabAttached {
            bridge_id,
            session_id: client.session_id,
            capabilities: negotiated_caps.clone(),
        };
        let (conn, mut inbox_rx, mut reader_task, mut writer_task) = CollabConn::spawn_from_stream(
            stream,
            reader,
            bridge_id,
            client.session_id,
            negotiated_caps,
            true,
            conn_cancel.clone(),
            |conn| {
                // Conn #1 may enable clipboard as soon as the companion reads
                // CollabAttached. Publish the attachment before sending it.
                self.attach(
                    CollabAttachment {
                        bridge_id,
                        pid: client.pid,
                        session_id: client.session_id,
                        companion_generation,
                        conn: Arc::clone(conn),
                    },
                    conn_cancel.clone(),
                );
                Some(attached_msg)
            },
        );
        info!(
            bridge_id,
            pid = client.pid,
            session_id = client.session_id,
            companion_generation,
            "attached Conn #3 UserCollab bridge"
        );

        let hub_for_dispatch = Arc::clone(self);
        let dispatch_conn = Arc::clone(&conn);
        let dispatch_cancel = conn_cancel.clone();
        let mut dispatch_task = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    _ = dispatch_cancel.cancelled() => break,
                    msg = inbox_rx.recv() => match msg {
                        Some(m) => m,
                        None => break,
                    },
                };
                if !hub_for_dispatch.dispatch_control(&dispatch_conn, &msg) {
                    debug!(bridge_id, kind = ?std::mem::discriminant(&msg), "unhandled Conn #3 control");
                }
            }
        });

        let mut exit_result = Ok(());
        let mut reader_done = false;
        let mut writer_done = false;
        let external_cancel;
        let detach_reason = tokio::select! {
            biased;
            res = &mut reader_task => {
                reader_done = true;
                external_cancel = shutdown.is_cancelled()
                    || session_cancel.is_cancelled()
                    || companion_cancel.is_cancelled();
                match res {
                    Ok(Ok(())) => "peer_eof",
                    Ok(Err(err)) => {
                        exit_result = Err(err);
                        "reader_error"
                    }
                    Err(_) => "reader_panicked",
                }
            }
            res = &mut writer_task => {
                writer_done = true;
                external_cancel = shutdown.is_cancelled()
                    || session_cancel.is_cancelled()
                    || companion_cancel.is_cancelled();
                match res {
                    Ok(Ok(())) => "writer_closed",
                    Ok(Err(err)) => {
                        exit_result = Err(err);
                        "writer_error"
                    }
                    Err(_) => "writer_panicked",
                }
            }
            _ = conn_cancel.cancelled() => {
                if shutdown.is_cancelled() {
                    external_cancel = true;
                    "service_stopping"
                } else if session_cancel.is_cancelled() {
                    external_cancel = true;
                    "console_session_changed"
                } else if companion_cancel.is_cancelled() {
                    external_cancel = true;
                    "companion_conn1_closed"
                } else {
                    external_cancel = false;
                    conn.shared.terminal_reason().unwrap_or("collab_cancelled")
                }
            }
        };

        // Immediately detach (generation-fenced) so Clipboard/Drag flip to unavailable now.
        conn_cancel.cancel();
        self.detach(bridge_id, detach_reason);
        watcher_task.abort();

        // Drain child tasks within <= 1.2s (well inside the <= 2s teardown guarantee),
        // preserving any reader/writer error that triggered conn_cancel before select! observed it.
        let mut drained_reader: Option<Result<Result<(), IpcError>, tokio::task::JoinError>> = None;
        let mut drained_writer: Option<Result<Result<(), IpcError>, tokio::task::JoinError>> = None;
        let drain = async {
            if !reader_done {
                drained_reader = Some((&mut reader_task).await);
                reader_done = true;
            }
            if !writer_done {
                drained_writer = Some((&mut writer_task).await);
                writer_done = true;
            }
            if !dispatch_task.is_finished() {
                let _ = (&mut dispatch_task).await;
            }
        };
        if tokio::time::timeout(COLLAB_TEARDOWN_BUDGET, drain)
            .await
            .is_err()
        {
            if !reader_done {
                reader_task.abort();
            }
            if !writer_done {
                writer_task.abort();
            }
            dispatch_task.abort();
        }
        if !external_cancel && exit_result.is_ok() {
            if let Some(Ok(Err(err))) = drained_reader {
                exit_result = Err(err);
            } else if let Some(Ok(Err(err))) = drained_writer {
                exit_result = Err(err);
            }
        }

        exit_result
    }
}

/// Companion-side (Session N) Conn #3 (`PipeRole::UserCollab`) client.
pub struct CollabClient {
    conn: Arc<CollabConn>,
    reader_task: JoinHandle<Result<(), IpcError>>,
    writer_task: JoinHandle<Result<(), IpcError>>,
}

impl CollabClient {
    /// Connects over an arbitrary duplex/pipe stream (used on Windows Named Pipes
    /// and Linux `tokio::io::duplex` tests).
    pub async fn connect_stream<S>(
        mut stream: S,
        pid: u32,
        session_id: u32,
        capabilities: Vec<String>,
        cancel: CancellationToken,
    ) -> Result<(Self, mpsc::Receiver<CollabControl>), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut reader = FrameReader::new();
        let hello = ControlMessage::Hello {
            role: PipeRole::UserCollab,
            pid,
            session_id,
            protocol_version: IPC_VERSION,
        };
        write_control_with_timeout(&mut stream, &hello, WRITE_TIMEOUT).await?;

        let welcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_frame(&mut stream))
            .await
            .map_err(|_| IpcError::Timeout("UserCollab Welcome"))??;
        match welcome {
            IpcFrame::Control(ControlMessage::Welcome {
                protocol_version, ..
            }) => {
                if protocol_version != IPC_VERSION {
                    return Err(IpcError::UnsupportedVersion(protocol_version));
                }
            }
            IpcFrame::Control(ControlMessage::Shutdown { reason }) => {
                return Err(IpcError::UnauthorizedClient(
                    reason.unwrap_or_else(|| "UserCollab rejected during Hello".to_owned()),
                ));
            }
            other => {
                return Err(IpcError::ProtocolViolation(format!(
                    "expected Welcome on UserCollab, got {other:?}"
                )));
            }
        }

        let capabilities = if capabilities.is_empty() {
            vec![CAP_CLIPBOARD_V1.to_owned(), CAP_FILE_DRAG_V1.to_owned()]
        } else {
            capabilities
        };
        let attach = ControlMessage::CollabAttach {
            capabilities: capabilities.clone(),
        };
        write_control_with_timeout(&mut stream, &attach, WRITE_TIMEOUT).await?;

        let attached = tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_frame(&mut stream))
            .await
            .map_err(|_| IpcError::Timeout("UserCollab CollabAttached"))??;
        let (bridge_id, server_session_id, negotiated_caps) = match attached {
            IpcFrame::Control(ControlMessage::CollabAttached {
                bridge_id,
                session_id,
                capabilities,
            }) => (bridge_id, session_id, capabilities),
            IpcFrame::Control(ControlMessage::Shutdown { reason }) => {
                return Err(IpcError::UnauthorizedClient(reason.unwrap_or_else(|| {
                    "UserCollab rejected during CollabAttach".to_owned()
                })));
            }
            other => {
                return Err(IpcError::ProtocolViolation(format!(
                    "expected CollabAttached on UserCollab, got {other:?}"
                )));
            }
        };

        if bridge_id == 0
            || server_session_id != session_id
            || negotiated_caps
                .iter()
                .any(|cap| !capabilities.contains(cap))
        {
            return Err(IpcError::UnauthorizedClient(
                "invalid CollabAttached binding".into(),
            ));
        }
        let (conn, inbox_rx, reader_task, writer_task) = CollabConn::spawn_from_stream(
            stream,
            reader,
            bridge_id,
            server_session_id,
            negotiated_caps,
            false,
            cancel,
            |_| None,
        );

        Ok((
            Self {
                conn,
                reader_task,
                writer_task,
            },
            inbox_rx,
        ))
    }

    /// Production Windows Named Pipe connection for Conn #3 (`PipeRole::UserCollab`).
    ///
    /// Authenticates the Named Pipe server PID against the installed SCM service
    /// PID BEFORE sending `Hello`, matching `UserViewerClient::open_named_pipe`.
    #[cfg(windows)]
    pub async fn connect_named_pipe(
        pipe_name: &str,
        service_name: &str,
        capabilities: Vec<String>,
        cancel: CancellationToken,
    ) -> Result<(Self, mpsc::Receiver<CollabControl>), IpcError> {
        use super::ipc::{ServicePipeConnectError, connect_verified_service_pipe};

        let (pipe, _) =
            connect_verified_service_pipe(service_name, pipe_name, Duration::from_secs(3))
                .await
                .map_err(|error| match error {
                    ServicePipeConnectError::NotRunning(status) => IpcError::UnauthorizedClient(format!(
                        "Windows service {service_name} is not active in SCM ({status:?}); refusing unauthenticated UserCollab pipe"
                    )),
                    ServicePipeConnectError::Pipe(err) => err,
                    ServicePipeConnectError::Changed { expected_pid, status } => IpcError::UnauthorizedClient(format!(
                        "service PID changed during UserCollab connect (expected {expected_pid}, now {status:?})"
                    )),
                })?;

        let session_id = super::user_bridge::current_windows_session_id().ok_or_else(|| {
            IpcError::UnauthorizedClient(
                "unable to determine current Windows session ID".to_owned(),
            )
        })?;

        Self::connect_stream(pipe, std::process::id(), session_id, capabilities, cancel).await
    }

    pub fn conn(&self) -> &Arc<CollabConn> {
        &self.conn
    }

    pub fn bridge_id(&self) -> u64 {
        self.conn.bridge_id()
    }

    /// Gracefully closes Conn #3 and drains reader/writer tasks within `<= 2s`.
    pub async fn close(self, reason: &str) {
        self.conn.close(reason);
        let mut r = self.reader_task;
        let mut w = self.writer_task;
        let drain = async {
            let _ = (&mut r).await;
            let _ = (&mut w).await;
        };
        if tokio::time::timeout(COLLAB_TEARDOWN_BUDGET, drain)
            .await
            .is_err()
        {
            r.abort();
            w.abort();
        }
    }
}

const DRAG_READINESS: &str = "file_drag_ready_v1";

#[cfg(any(windows, test))]
impl CollabConn {
    pub(super) async fn publish_drag_ready(&self, ready: bool) -> Result<(), IpcError> {
        self.send_control(CollabControl::Extension {
            req_id: None,
            kind: DRAG_READINESS.into(),
            payload_json: ready.to_string(),
        })
        .await
    }
}

/// Run the interactive user's clipboard and drag adapters on the authenticated
/// Conn #3 pipe. The pipe name is the one returned by `ServiceConfig::user_pipe_name`.
#[cfg(windows)]
pub async fn run_windows_companion_collab_session(
    pipe_name: &str,
    cancel: CancellationToken,
) -> Result<(), IpcError> {
    use super::{
        collab_clipboard::{CompanionClipboardRunner, RelayHostCompanionBackend},
        collab_drag::{CompanionDragRunner, WindowsCompanionDragBackend},
    };

    // The configured service name is already a safe pipe component. Recover it
    // from the canonical pipe name to keep the existing SCM PID check, including
    // for custom service names.
    let service_name = service_name_for_collab_pipe(pipe_name)?;
    let session = cancel.child_token();
    let _cancel_on_exit = session.clone().drop_guard();
    let (client, mut inbox) = tokio::select! {
        biased;
        _ = session.cancelled() => return Ok(()),
        result = CollabClient::connect_named_pipe(
            pipe_name,
            service_name,
            vec![CAP_CLIPBOARD_V1.to_owned(), CAP_FILE_DRAG_V1.to_owned(), CAP_NOTIFICATIONS_V1.to_owned()],
            session.clone(),
        ) => result?,
    };
    let notifications = client.conn().notification_lane();
    if let Some(lane) = notifications.clone() {
        crate::windows_notifications::start_companion(
            lane,
            client.conn().session_id(),
            client.conn().cancel_token().clone(),
        );
    }
    // Never queue a second STA install behind an abandoned startup.
    static INSTALL: Semaphore = Semaphore::const_new(1);
    let drag_negotiated = client
        .conn()
        .capabilities()
        .iter()
        .any(|c| c == CAP_FILE_DRAG_V1);
    let mut drag_start = tokio::task::JoinSet::new();
    let mut retry_drag = tokio::time::interval(Duration::from_secs(2));
    retry_drag.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pending_edge = None;
    let mut drag = None;
    let conn = client.conn();
    let bridge_id = conn.bridge_id();
    let clipboard_negotiated = conn
        .capabilities()
        .iter()
        .any(|cap| cap == CAP_CLIPBOARD_V1);
    let mut clipboard = None;
    let mut clipboard_start = tokio::task::JoinSet::new();
    let mut retry_clipboard = tokio::time::interval(Duration::from_secs(2));
    retry_clipboard.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let result = if notifications.is_none()
        && !clipboard_negotiated
        && !drag_negotiated
        && !session.is_cancelled()
    {
        Err(std::io::Error::other("no Conn #3 companion backend available").into())
    } else {
        loop {
            let control = tokio::select! {
                biased;
                _ = session.cancelled() => break,
                _ = conn.cancel_token().cancelled() => break,
                _ = retry_drag.tick(), if drag_negotiated && drag.is_none() && drag_start.is_empty() => {
                    if let Ok(permit) = INSTALL.try_acquire() {
                        drag_start.spawn_blocking(move || {
                            let _permit = permit;
                            WindowsCompanionDragBackend::start()
                        });
                    }
                    continue;
                }
                started = drag_start.join_next(), if !drag_start.is_empty() => {
                    let result = started.expect("drag startup in flight")
                        .map_err(std::io::Error::other).and_then(|result| result);
                    match result {
                        Ok(backend) => {
                            let events = backend.events();
                            let runner = CompanionDragRunner::new(conn.clone(), backend);
                            let forwarder = runner.spawn_capture_forwarder(events);
                            if let Some(edge) = pending_edge.take() {
                                runner.handle_control(edge).await;
                            }
                            drag = Some((runner, forwarder));
                            if conn.publish_drag_ready(true).await.is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            warn!(bridge_id, %error, "Conn #3 drag STA unavailable; retrying");
                        }
                    }
                    continue;
                }
                _ = retry_clipboard.tick(), if clipboard_negotiated && clipboard.is_none() && clipboard_start.is_empty() => {
                    // STA initialization waits for a Win32 thread. Keep reading
                    // drag controls while it starts or the clipboard is busy.
                    clipboard_start.spawn_blocking(RelayHostCompanionBackend::start);
                    continue;
                }
                attempt = clipboard_start.join_next(), if !clipboard_start.is_empty() => {
                    match attempt.expect("clipboard startup in flight") {
                        Ok(Ok((backend, snapshots))) => {
                            let runner = CompanionClipboardRunner::new(conn.clone(), backend.clone());
                            let forwarder = runner.spawn_snapshot_forwarder(snapshots);
                            clipboard = Some((runner, backend, forwarder));
                        }
                        Ok(Err(error)) => {
                            // Unavailable is already the attachment's state.
                            // A retry must not block drag dispatch to report it again.
                            debug!(bridge_id, %error, "Conn #3 clipboard STA unavailable; retrying");
                        }
                        Err(error) => {
                            warn!(bridge_id, %error, "Conn #3 clipboard STA startup task failed");
                        }
                    }
                    continue;
                }
                control = inbox.recv() => match control {
                    Some(control) => control,
                    None => break,
                },
            };
            if let Some((runner, _, _)) = &clipboard
                && runner.handle_control(control.clone()).await
            {
                continue;
            }
            if drag.is_none()
                && matches!(
                    control,
                    CollabControl::DragArmEdge { .. } | CollabControl::DragClearEdge
                )
            {
                pending_edge = Some(control);
                continue;
            }
            if let Some((runner, _)) = &drag
                && runner.handle_control(control.clone()).await
            {
                continue;
            }
            if let Some(reply) = unavailable_companion_reply(control)
                && conn.send_control(reply).await.is_err()
            {
                break;
            }
        }
        Ok(())
    };

    session.cancel();
    drop(drag_start);
    if let Some((runner, forwarder)) = drag {
        runner.cancel_all();
        let _ = forwarder.await;
    }
    if let Some((runner, backend, forwarder)) = clipboard {
        backend.shutdown();
        runner.clear_pinned();
        let _ = forwarder.await;
    }
    client.close("companion_collab_stopped").await;
    result
}

#[cfg(any(windows, test))]
fn service_name_for_collab_pipe(pipe_name: &str) -> Result<&str, IpcError> {
    const PREFIX: &str = r"\\.\pipe\MioCube.User.";
    let service_name = pipe_name
        .strip_prefix(PREFIX)
        .ok_or_else(|| IpcError::ProtocolViolation("expected the MioCube user pipe path".into()))?;
    super::config::validate_service_name(service_name).map_err(IpcError::ProtocolViolation)?;
    Ok(service_name)
}

#[cfg(any(windows, test))]
fn unavailable_companion_reply(request: CollabControl) -> Option<CollabControl> {
    use crate::clipboard::ClipboardError;
    Some(match request {
        CollabControl::ClipboardReadRequest { req_id, .. } => {
            CollabControl::ClipboardReadResponse {
                req_id,
                result: Err(ClipboardError::Unavailable),
            }
        }
        CollabControl::ClipboardPinFilesRequest { req_id, .. } => {
            CollabControl::ClipboardPinFilesResponse {
                req_id,
                result: Err(ClipboardError::Unavailable),
            }
        }
        CollabControl::ClipboardPinnedFileStreamOpen { req_id, .. } => {
            CollabControl::ClipboardPinnedFileStreamOpenResponse {
                req_id,
                result: Err(ClipboardError::Unavailable),
            }
        }
        CollabControl::ClipboardInstallDelayedRequest { req_id, .. } => {
            CollabControl::ClipboardInstallDelayedResponse {
                req_id,
                result: Err(ClipboardError::Unavailable),
            }
        }
        CollabControl::DragPrepareDrop { req_id, .. } => CollabControl::DragPrepareDropReply {
            req_id,
            result: Err(super::collab_drag::FILE_DRAG_UNAVAILABLE_ERROR.into()),
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn(capacity: usize) -> (Arc<CollabConn>, mpsc::Receiver<IpcFrame>) {
        let (outbound_tx, outbound_rx) = mpsc::channel(capacity);
        let conn = Arc::new(CollabConn {
            bridge_id: 1,
            session_id: 1,
            capabilities: Vec::new(),
            outbound_tx,
            cancel: CancellationToken::new(),
            rpc_permits: Arc::new(Semaphore::new(COLLAB_MAX_INFLIGHT_RPCS)),
            next_req_id: AtomicU64::new(1),
            next_stream_id: AtomicU64::new(1),
            next_clipboard_id: AtomicU64::new(1),
            shared: Arc::new(ConnSharedState::new(None)),
        });
        (conn, outbound_rx)
    }

    #[tokio::test]
    async fn recovery_is_one_ordered_item_at_the_full_card_limit_and_when_empty() {
        use miocube_core::notifications::NotificationDrawer;
        use miocube_types::notifications::{NotificationCardDto, NotificationHostCommand};

        let service = Arc::new(NotificationLane::new(1, true));
        let companion = Arc::new(NotificationLane::new(1, false));
        service.generation.store(1, Ordering::Release);
        let mut inbox = companion.take_receiver().unwrap();
        let relay = |message| {
            let CollabControl::Notification {
                bridge_id,
                bridge_generation,
                payload,
            } = message
            else {
                panic!("unexpected control frame");
            };
            companion.accept(bridge_id, bridge_generation, payload);
        };
        assert!(service.send(NotificationFrame::Configure { enabled: false }));
        relay(service.next().await.unwrap());
        assert!(matches!(
            inbox.try_recv(),
            Ok((1, _, NotificationFrame::Configure { .. }))
        ));

        let origin_device_id = NodeId::from_bytes([7; 32]);
        let epoch = NotificationId([8; 16]);
        let user_session = NotificationCounter(9);
        let mut drawer = NotificationDrawer::new(user_session);
        for total in [63, 64, 0] {
            let items = (0..total)
                .map(|id| NotificationFeedItemDto {
                    origin_device_id,
                    epoch,
                    card: NotificationCardDto {
                        item_id: NotificationId([id; 16]),
                        revision: NotificationCounter(1),
                        app_name: "a".repeat(96),
                        title: Some("t".repeat(192)),
                        preview: Some("p".repeat(512)),
                        actions: Vec::new(),
                    },
                    remaining_ms: 60_000,
                    action_remaining_ms: 0,
                })
                .collect::<Vec<_>>();
            assert!(service.send(NotificationFrame::Command(
                NotificationHostCommand::ClearScope {
                    user_session,
                    origin_device_id,
                    epoch,
                }
            )));
            assert!(service.send(NotificationFrame::Recovery {
                user_session,
                origin_device_id,
                epoch,
                items: items.clone(),
            }));
            relay(service.next().await.unwrap());
            let part_count = items.len().div_ceil(RECOVERY_ITEMS_PER_FRAME).max(1);
            for part in 0..part_count {
                relay(service.next().await.unwrap());
                if part == 0 {
                    let (1, _, NotificationFrame::Command(clear)) = inbox.try_recv().unwrap()
                    else {
                        panic!("ClearScope must precede recovery");
                    };
                    assert!(drawer.observe(0, &clear));
                }
                if part + 1 < part_count {
                    assert!(matches!(
                        inbox.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                }
            }
            let (
                1,
                _,
                NotificationFrame::Recovery {
                    user_session,
                    origin_device_id,
                    epoch,
                    items: recovered,
                },
            ) = inbox.try_recv().unwrap()
            else {
                panic!("expected exactly one reassembled recovery");
            };
            assert_eq!(recovered, items);
            assert!(drawer.replace_scope(0, user_session, origin_device_id, epoch, recovered));
            assert_eq!(drawer.snapshot(0), items);
        }
        assert!(!companion.stopped.is_cancelled());
    }

    #[tokio::test]
    async fn an_interrupted_recovery_never_delivers_a_partial_or_old_generation() {
        use miocube_types::notifications::NotificationCardDto;

        let service = Arc::new(NotificationLane::new(1, true));
        let companion = Arc::new(NotificationLane::new(1, false));
        service.generation.store(1, Ordering::Release);
        let mut inbox = companion.take_receiver().unwrap();
        let relay = |message| {
            let CollabControl::Notification {
                bridge_id,
                bridge_generation,
                payload,
            } = message
            else {
                panic!("unexpected control frame");
            };
            companion.accept(bridge_id, bridge_generation, payload);
        };
        assert!(service.send(NotificationFrame::Configure { enabled: false }));
        relay(service.next().await.unwrap());
        inbox.try_recv().unwrap();
        let origin_device_id = NodeId::from_bytes([2; 32]);
        let epoch = NotificationId([3; 16]);
        let item = |id| NotificationFeedItemDto {
            origin_device_id,
            epoch,
            card: NotificationCardDto {
                item_id: NotificationId([id; 16]),
                revision: NotificationCounter(1),
                app_name: "App".into(),
                title: None,
                preview: None,
                actions: Vec::new(),
            },
            remaining_ms: 60_000,
            action_remaining_ms: 0,
        };
        assert!(service.send(NotificationFrame::Recovery {
            user_session: NotificationCounter(1),
            origin_device_id,
            epoch,
            items: vec![item(1), item(2), item(3)],
        }));
        relay(service.next().await.unwrap());
        assert!(matches!(
            inbox.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let old_tail = service.next().await.unwrap();
        service.generation.store(2, Ordering::Release);
        assert!(service.send(NotificationFrame::Configure { enabled: false }));
        relay(service.next().await.unwrap());
        relay(old_tail);
        assert!(matches!(
            inbox.try_recv(),
            Ok((2, _, NotificationFrame::Configure { .. }))
        ));
        assert!(matches!(
            inbox.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(!companion.stopped.is_cancelled());
    }

    #[test]
    fn canonical_companion_pipe_keeps_custom_scm_service_name() {
        let config =
            super::super::config::ServiceConfig::new(Some("MioCube-Test.2".into()), None).unwrap();
        let pipe = config.user_pipe_name();
        assert_eq!(
            service_name_for_collab_pipe(&pipe).unwrap(),
            config.service_name
        );
        assert!(service_name_for_collab_pipe(&config.agent_pipe_name()).is_err());
    }

    #[test]
    fn unavailable_companion_backend_declines_its_rpcs() {
        assert_eq!(
            unavailable_companion_reply(CollabControl::ClipboardPinFilesRequest {
                req_id: 21,
                revision: 1,
            }),
            Some(CollabControl::ClipboardPinFilesResponse {
                req_id: 21,
                result: Err(crate::clipboard::ClipboardError::Unavailable),
            }),
        );
        let reply = unavailable_companion_reply(CollabControl::DragPrepareDrop {
            req_id: 2,
            drop_id: 23,
            selection: super::super::collab_proto::CollabDragSelection { items: Vec::new() },
        });
        assert!(matches!(
            reply,
            Some(CollabControl::DragPrepareDropReply {
                req_id: 2,
                result: Err(_),
            })
        ));
    }

    #[tokio::test]
    async fn clipboard_enable_replays_the_latest_snapshot_without_reconnecting() {
        use super::super::collab_clipboard::ServiceClipboardHost;
        use crate::system_clipboard::ClipboardHost;

        let hub = Arc::new(CollabHub::new());
        let (mut conn, _outbound) = test_conn(8);
        Arc::get_mut(&mut conn)
            .unwrap()
            .capabilities
            .push(CAP_CLIPBOARD_V1.into());
        hub.attach(
            CollabAttachment {
                bridge_id: 1,
                pid: 1,
                session_id: 1,
                companion_generation: 1,
                conn: conn.clone(),
            },
            conn.cancel_token().clone(),
        );
        let snapshot = |revision| CollabControl::ClipboardSnapshot {
            revision,
            formats: vec![crate::clipboard::Format::PlainUtf8],
            owned: false,
        };
        assert!(hub.dispatch_control(&conn, &snapshot(3)));
        let create_host = || {
            let (render_tx, _) = mpsc::channel(1);
            let (host, _) = ServiceClipboardHost::new(
                hub.clone(),
                render_tx,
                Arc::new(Notify::new()),
                Arc::new(|_| {}),
            );
            hub.register_handler(host.clone());
            host
        };
        let old = create_host();
        assert!(old.is_available());
        assert!(old.still_current(old.observed().revision));
        assert_eq!(
            old.observed().formats,
            [crate::clipboard::Format::PlainUtf8]
        );
        let old_revision = old.observed().revision;
        old.close().await;
        assert!(!old.is_available());
        assert!(hub.dispatch_control(&conn, &snapshot(4)));
        let new = create_host();
        assert!(new.is_available());
        assert_ne!(new.observed().revision, old_revision);
        assert!(!new.still_current(old_revision));
        assert!(hub.detach(conn.bridge_id(), "test"));
        assert!(!new.is_available());
        assert!(new.observed().formats.is_empty());
        new.close().await;
    }

    #[tokio::test]
    async fn saturated_outbound_queue_does_not_drop_the_latest_drag_edge() {
        let (conn, outbound) = test_conn(1);
        conn.outbound_tx
            .try_send(IpcFrame::Control(ControlMessage::Ping { seq: 1 }))
            .unwrap();
        let cursor = crate::desktop_input::Point::new(1, 2);
        let delta = crate::desktop_input::Point::new(1, 0);
        conn.set_drag_edge(Some((cursor, delta)));
        conn.set_drag_edge(None);
        assert!(conn.is_open());

        let (writer, mut reader) = tokio::io::duplex(8192);
        let task = tokio::spawn(run_writer_loop(
            writer,
            outbound,
            conn.shared.clone(),
            conn.cancel.clone(),
        ));
        let mut frames = FrameReader::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut saw_clear = false;
            let mut saw_ping = false;
            for _ in 0..2 {
                match frames.read_control(&mut reader).await.unwrap() {
                    ControlMessage::Ping { seq: 1 } => saw_ping = true,
                    ControlMessage::CollabMessage {
                        message: CollabControl::DragClearEdge,
                    } => {
                        saw_clear = true;
                    }
                    other => panic!("unexpected outbound frame: {other:?}"),
                }
            }
            assert!(saw_clear && saw_ping);
        })
        .await
        .unwrap();
        conn.cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[test]
    fn stale_attach_and_detach_cannot_replace_the_latest_snapshot() {
        let hub = CollabHub::new();
        let (mut newer, _newer_outbound) = test_conn(1);
        Arc::get_mut(&mut newer).unwrap().bridge_id = 2;
        let attachment = |bridge_id, conn| CollabAttachment {
            bridge_id,
            pid: 1,
            session_id: 1,
            companion_generation: 1,
            conn,
        };
        hub.attach(attachment(2, Arc::clone(&newer)), CancellationToken::new());
        let (older, _older_outbound) = test_conn(1);
        hub.attach(attachment(1, Arc::clone(&older)), CancellationToken::new());
        assert!(older.cancel.is_cancelled());
        assert_eq!(hub.active().unwrap().bridge_id, 2);
        let receiver = hub.subscribe();
        assert_eq!(
            receiver.borrow().as_ref().map(|active| active.bridge_id),
            Some(2)
        );
        assert!(!hub.detach(1, "stale"));
        assert_eq!(
            receiver.borrow().as_ref().map(|active| active.bridge_id),
            Some(2)
        );
        assert!(hub.detach(2, "done"));
        assert!(receiver.borrow().is_none());
    }

    #[tokio::test]
    async fn cancellation_waiting_for_outbound_preserves_stream_credit() {
        let (conn, mut outbound) = test_conn(1);
        conn.outbound_tx
            .try_send(IpcFrame::Control(ControlMessage::Ping { seq: 1 }))
            .unwrap();
        let stream = conn
            .open_outgoing_stream(7, BinaryChannelKind::FileChunk, 1)
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), stream.send_chunk(0, b"a"))
                .await
                .is_err()
        );
        assert_eq!(
            stream.state.credits.available_permits(),
            COLLAB_WINDOW_CHUNKS as usize
        );
        assert!(matches!(
            outbound.recv().await,
            Some(IpcFrame::Control(ControlMessage::Ping { seq: 1 }))
        ));
        stream.send_chunk(0, b"a").await.unwrap();
        assert_eq!(
            stream.state.credits.available_permits(),
            COLLAB_WINDOW_CHUNKS as usize - 1
        );
        conn.close("test_complete");
    }

    #[tokio::test]
    async fn credit_starved_stream_does_not_reserve_outbound_capacity() {
        let (conn, mut outbound) = test_conn(1);
        let stream = conn
            .open_outgoing_stream(8, BinaryChannelKind::FileChunk, 1)
            .unwrap();
        let held = stream
            .state
            .credits
            .try_acquire_many(COLLAB_WINDOW_CHUNKS)
            .unwrap();
        let send = stream.send_chunk(0, b"a");
        tokio::pin!(send);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut send)
                .await
                .is_err()
        );
        assert!(
            conn.outbound_tx
                .try_send(IpcFrame::Control(ControlMessage::Ping { seq: 2 }))
                .is_ok()
        );
        drop(held);
        assert!(matches!(
            outbound.recv().await,
            Some(IpcFrame::Control(ControlMessage::Ping { seq: 2 }))
        ));
        tokio::time::timeout(Duration::from_secs(1), &mut send)
            .await
            .unwrap()
            .unwrap();
        conn.close("test_complete");
    }

    #[test]
    fn cancelled_pins_return_to_the_same_connection_even_after_oneshot_send() {
        let (conn, mut outbound) = test_conn(1);
        for selection_id in 1..=24 {
            let reply = PendingReply {
                message: Some(CollabControl::ClipboardPinFilesResponse {
                    req_id: selection_id,
                    result: Ok((
                        selection_id,
                        crate::clipboard::FileSelectionManifest { entries: vec![] },
                    )),
                }),
                outbound: conn.outbound_tx.clone(),
                cancel: conn.cancel.clone(),
            };
            let (tx, rx) = oneshot::channel();
            match selection_id % 3 {
                0 => drop(reply),
                1 => {
                    drop(rx);
                    assert!(tx.send(reply).is_err());
                }
                _ => {
                    assert!(tx.send(reply).is_ok());
                    drop(rx);
                }
            }
            assert!(matches!(outbound.try_recv(), Ok(IpcFrame::Control(
                ControlMessage::CollabMessage {
                    message: CollabControl::ClipboardUnpinFiles { selection_id: id }
                }
            )) if id == selection_id));
            assert!(conn.is_open());
        }
    }

    #[tokio::test]
    async fn receive_timeout_does_not_consume_a_later_chunk_or_its_credit() {
        let (conn, _outbound) = test_conn(1);
        conn.outbound_tx
            .try_send(IpcFrame::Control(ControlMessage::Ping { seq: 1 }))
            .unwrap();
        let mut incoming = conn
            .register_incoming_stream(9, BinaryChannelKind::FileChunk, 1)
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), incoming.next_chunk())
                .await
                .is_err()
        );
        let sender = conn
            .shared
            .incoming_streams
            .lock()
            .unwrap()
            .get(&9)
            .unwrap()
            .tx
            .clone();
        let body = BinaryFrame::decode_owned(zeroize::Zeroizing::new(vec![
            BinaryChannelKind::FileChunk as u8,
            42,
        ]))
        .unwrap();
        assert!(sender.try_send(Ok((0, body))).is_ok());
        let packet = tokio::time::timeout(Duration::from_secs(1), incoming.next_chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(packet.payload, vec![42]);
        assert_eq!(
            conn.shared.pending_credits.lock().unwrap().get(&9),
            Some(&1)
        );
        conn.close("test_complete");
    }

    #[tokio::test]
    async fn abandoned_finish_with_a_full_queue_closes_the_connection() {
        let (conn, _outbound) = test_conn(1);
        conn.outbound_tx
            .try_send(IpcFrame::Control(ControlMessage::Ping { seq: 1 }))
            .unwrap();
        let stream = conn
            .open_outgoing_stream(11, BinaryChannelKind::FileChunk, 1)
            .unwrap();
        let mut finish = Box::pin(stream.finish(Some("incomplete".to_owned())));
        assert!(futures_util::poll!(&mut finish).is_pending());
        assert!(conn.is_open());

        drop(finish);
        assert!(!conn.is_open());
        assert_eq!(
            conn.shared.terminal_reason(),
            Some("outbound_control_queue_full")
        );
    }

    #[tokio::test]
    async fn full_stream_error_does_not_block_other_connection_frames() {
        let (conn, mut outbound) = test_conn(8);
        let mut incoming = conn
            .register_incoming_stream(13, BinaryChannelKind::FileChunk, 1)
            .unwrap();
        let (mut peer, input) = tokio::io::duplex(8192);
        let (inbox_tx, _inbox_rx) = mpsc::channel(8);
        let reader_conn = Arc::clone(&conn);
        let task = tokio::spawn(async move {
            let mut reader = FrameReader::new();
            run_reader_loop(
                input,
                &mut reader,
                reader_conn.outbound_tx.clone(),
                inbox_tx,
                Arc::clone(&reader_conn.shared),
                reader_conn.cancel.clone(),
            )
            .await
        });
        for offset in 0..COLLAB_WINDOW_CHUNKS {
            let payload = CollabChunkHeader {
                subkind: 1,
                stream_id: 13,
                offset_or_seq: u64::from(offset),
            }
            .encode(&[offset as u8])
            .unwrap();
            write_frame_with_timeout(
                &mut peer,
                &IpcFrame::Binary(BinaryFrame {
                    channel: BinaryChannelKind::FileChunk,
                    payload,
                }),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        }
        write_frame_with_timeout(
            &mut peer,
            &IpcFrame::Control(ControlMessage::CollabMessage {
                message: CollabControl::StreamEnd {
                    stream_id: 13,
                    error: Some("incomplete".to_owned()),
                },
            }),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        write_frame_with_timeout(
            &mut peer,
            &IpcFrame::Control(ControlMessage::Ping { seq: 99 }),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(1), outbound.recv())
            .await
            .unwrap();
        assert!(matches!(
            pong,
            Some(IpcFrame::Control(ControlMessage::Pong { seq: 99 }))
        ));
        for offset in 0..COLLAB_WINDOW_CHUNKS {
            let packet = incoming.next_chunk().await.unwrap().unwrap();
            assert_eq!(packet.offset_or_seq, u64::from(offset));
            assert_eq!(packet.payload, vec![offset as u8]);
        }
        assert!(
            incoming
                .next_chunk()
                .await
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
        conn.close("test_complete");
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn async_save_error_reply_waits_for_outbound_capacity() {
        let (conn, mut outbound) = test_conn(1);
        conn.try_send_control(CollabControl::DragClearEdge).unwrap();
        let reply = CollabControl::DragDropSaveReply {
            req_id: 7,
            result: Err("destination unavailable".into()),
        };
        let send = conn.send_control(reply.clone());
        tokio::pin!(send);
        assert!(futures_util::poll!(&mut send).is_pending());

        outbound.recv().await.unwrap();
        send.await.unwrap();
        assert!(matches!(
            outbound.recv().await.unwrap(),
            IpcFrame::Control(ControlMessage::CollabMessage { message }) if message == reply
        ));
        assert!(conn.is_open());
    }

    #[tokio::test]
    async fn saturated_queue_fails_waiters_instead_of_losing_lease_release() {
        let (conn, mut outbound) = test_conn(COLLAB_OUTBOUND_QUEUE_CAP);
        let pending = conn.call(
            |req_id| CollabControl::DragDropSave {
                req_id,
                drop_id: 42,
                directory: "/unused".into(),
            },
            Duration::from_secs(30 * 60),
        );
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert_eq!(outbound.len(), 1);
        for _ in 1..COLLAB_OUTBOUND_QUEUE_CAP {
            conn.try_send_control(CollabControl::DragClearEdge).unwrap();
        }

        assert!(
            !conn.send_control_reliable(CollabControl::ClipboardPasteLeaseRelease { lease_id: 17 })
        );
        let error = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .expect("saturation must wake an RPC waiter promptly")
            .unwrap_err();
        assert!(matches!(error, IpcError::Io(err) if err.kind() == std::io::ErrorKind::BrokenPipe));
        assert_eq!(
            conn.shared.terminal_reason(),
            Some("outbound_control_queue_full")
        );
        assert!(!conn.is_open());
        outbound.close();
    }

    #[tokio::test]
    async fn serve_connection_propagates_reader_protocol_error_and_reason() {
        use tokio::io::AsyncWriteExt;

        struct RecordingHandler {
            detach_reasons: Mutex<Vec<String>>,
        }
        impl CollabSubsystemHandler for RecordingHandler {
            fn capabilities(&self) -> &'static [&'static str] {
                &[]
            }
            fn on_attach(&self, _attachment: &CollabAttachment) {}
            fn on_detach(&self, _bridge_id: u64, reason: &str) {
                self.detach_reasons
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(reason.to_owned());
            }
            fn handle_message(
                self: Arc<Self>,
                _bridge_id: u64,
                _conn: &Arc<CollabConn>,
                _message: &CollabControl,
            ) -> bool {
                false
            }
        }

        let hub = Arc::new(CollabHub::new());
        let recorder = Arc::new(RecordingHandler {
            detach_reasons: Mutex::new(Vec::new()),
        });
        hub.register_handler(recorder.clone());

        let (server_io, mut client_io) = tokio::io::duplex(4096);
        let shutdown = CancellationToken::new();
        let session_cancel = CancellationToken::new();
        let companion_cancel = CancellationToken::new();
        let hub_clone = Arc::clone(&hub);
        let server = tokio::spawn(async move {
            hub_clone
                .serve_connection(
                    server_io,
                    FrameReader::new(),
                    ValidatedPipeClient {
                        pid: 42,
                        session_id: 1,
                    },
                    1,
                    shutdown,
                    session_cancel,
                    companion_cancel,
                )
                .await
        });

        write_control_with_timeout(
            &mut client_io,
            &ControlMessage::CollabAttach {
                capabilities: Vec::new(),
            },
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        let mut client_reader = FrameReader::new();
        let attached = tokio::time::timeout(
            Duration::from_secs(1),
            client_reader.read_frame(&mut client_io),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            attached,
            IpcFrame::Control(ControlMessage::CollabAttached { .. })
        ));

        // Send a 12-byte header with invalid magic to force an immediate reader InvalidMagic error.
        let bogus = [0xFFu8; 12];
        client_io.write_all(&bogus).await.unwrap();
        client_io.flush().await.unwrap();

        let res = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server exited promptly")
            .expect("server task did not panic");
        assert!(
            res.is_err(),
            "reader protocol error must propagate instead of collapsing to Ok(())"
        );
        let reasons = recorder
            .detach_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert_eq!(reasons, vec!["reader_error".to_owned()]);
    }

    #[test]
    fn companion_launch_command_line_formats_tray_and_interactive_modes() {
        let exe = std::path::Path::new(r"C:\Program Files\MioCube\MioCube-Onboarding.exe");
        assert_eq!(
            companion_launch_command_line(exe, CompanionLaunchMode::Tray),
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --tray"#
        );
        assert_eq!(
            companion_launch_command_line(exe, CompanionLaunchMode::Interactive),
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe""#
        );
    }

    #[test]
    fn service_host_detection_gates_auto_recovery_to_session_zero_service_only() {
        let svc_args = vec!["MioCube-Onboarding.exe".into(), "--service".into()];
        let tray_args = vec!["MioCube-Onboarding.exe".into(), "--tray".into()];
        assert!(is_service_host_process(
            Some("MioCube-Onboarding.exe"),
            &svc_args,
            true
        ));
        assert!(is_service_host_process(
            Some("miocube-onboarding.exe"),
            &svc_args,
            true
        ));
        assert!(!is_service_host_process(
            Some("MioCube-Onboarding.exe"),
            &svc_args,
            false
        ));
        assert!(!is_service_host_process(
            Some("MioCube-Onboarding.exe"),
            &tray_args,
            true
        ));
        assert!(!is_service_host_process(
            Some("miocube-native-test.exe"),
            &svc_args,
            true
        ));
    }

    #[test]
    fn companion_recovery_policy_handles_headless_tray_quit_and_backoff_resets() {
        let mut policy = CompanionRecoveryPolicy::default();

        // Headless / no active interactive user session skips cleanly without error.
        assert_eq!(
            policy.evaluate(false, false, None, Duration::ZERO),
            RecoveryDecision::SkipNoActiveSession
        );
        assert_eq!(
            policy.evaluate(false, false, Some(0), Duration::ZERO),
            RecoveryDecision::SkipNoActiveSession
        );
        assert_eq!(
            policy.evaluate(false, false, Some(u32::MAX), Duration::ZERO),
            RecoveryDecision::SkipNoActiveSession
        );

        // Explicit Quit Tray suspends auto-relaunch even when Session 1 is active.
        assert_eq!(
            policy.evaluate(false, true, Some(1), Duration::ZERO),
            RecoveryDecision::SkipSuspended
        );

        // Active user session without Conn #3 launches immediately, then backs off on failure.
        assert_eq!(
            policy.evaluate(false, false, Some(1), Duration::ZERO),
            RecoveryDecision::LaunchNow { session_id: 1 }
        );
        let d1 = policy.record_attempt_failed();
        let d2 = policy.record_attempt_failed();
        assert_eq!(d1, Duration::from_secs(10));
        assert_eq!(d2, Duration::from_secs(20));
        assert_eq!(
            policy.evaluate(false, false, Some(1), Duration::from_secs(5)),
            RecoveryDecision::Backoff(Duration::from_secs(5))
        );

        // Switching to a new active console session resets backoff and launches immediately.
        assert_eq!(
            policy.evaluate(false, false, Some(2), Duration::from_secs(15)),
            RecoveryDecision::LaunchNow { session_id: 2 }
        );

        // Once attached, recovery stays idle and clears failure count.
        assert_eq!(
            policy.evaluate(true, false, Some(2), Duration::ZERO),
            RecoveryDecision::WaitAttached
        );
        assert_eq!(policy.record_attempt_failed(), Duration::from_secs(10));
        policy.record_attached();
        assert_eq!(policy.record_attempt_failed(), Duration::from_secs(10));
    }
}

//! Decoupled resettable audio transport (`MemberService::DesktopStreamAudio`,
//! QUIC `priority = 1`), scoped strictly to `(session_id, audio_epoch)` and
//! completely independent from video `media_epoch` / `MediaReset`.

use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{MemberConnection, MemberStreamLease};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{
    data_stream::{DataReader, DataStream, DataWriter},
    desktop_stream_wire::{
        self as wire, AUDIO_FLAG_DISCONTINUITY, AUDIO_FRAME_HEADER_BYTES, AUDIO_RESET_BACKLOG,
        AUDIO_RESET_DEVICE_CHANGED, AUDIO_RESET_DISABLED, AUDIO_RESET_STOPPED, AudioFrame,
        AudioHostState, AudioResetReason, AudioStreamHeader, HostControl, StreamSettings,
    },
    member_service::MemberService,
    native_member_services::ServiceTransport,
};

use super::{
    BacklogSignal, PlaybackStatus, ViewerRegistration,
    audio_engine::{AUDIO_FRAME_SAMPLES_PER_CH, AdaptiveJitterBuffer},
};

/// Bounded send backlog / queued-age budget for the `priority = 1` audio stream.
/// Exceeding this budget resets only the audio stream (`audio_epoch += 1`),
/// discards queued stale frames, and never touches video `media_epoch`.
pub const DEFAULT_AUDIO_BACKLOG_BUDGET: Duration = Duration::from_millis(150);

const AUDIO_QUEUE_CAPACITY: usize = 16;

/// Single-writer handle into `HostSession`'s dedicated control writer loop.
/// Neither video nor audio ever acquires a raw `DataWriter` lock or cancels a
/// partial `write_all` on timeout.
#[derive(Clone)]
pub(super) struct HostControlSender {
    tx: mpsc::Sender<HostControl>,
}

impl HostControlSender {
    pub(super) fn new(tx: mpsc::Sender<HostControl>) -> Self {
        Self { tx }
    }

    pub(super) fn try_input_reply(&self, message: HostControl) -> io::Result<()> {
        self.tx
            .try_send(message)
            .map_err(|_| io::Error::other("desktop input reply queue blocked"))
    }

    pub(super) async fn send(
        &self,
        cancel: &CancellationToken,
        done: &CancellationToken,
        message: HostControl,
    ) -> io::Result<bool> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(false),
            _ = done.cancelled() => Ok(false),
            sent = self.tx.send(message) => Ok(sent.is_ok()),
        }
    }

    pub(super) async fn send_cancellable(
        &self,
        cancel: &CancellationToken,
        message: HostControl,
    ) -> io::Result<bool> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(false),
            sent = self.tx.send(message) => Ok(sent.is_ok()),
        }
    }
}

pub(super) struct IncomingAudio {
    pub header: AudioStreamHeader,
    pub reader: DataReader,
    pub transport: ServiceTransport,
}

impl IncomingAudio {
    pub(super) fn stop(&mut self, code: u32) {
        self.reader.stop(code);
    }
}

struct LatestAudioSlotState {
    pending: Option<IncomingAudio>,
    paused: bool,
    min_accept_epoch: u64,
    last_admitted_epoch: u64,
    rejected_at_admission: u64,
}

impl Default for LatestAudioSlotState {
    fn default() -> Self {
        Self {
            pending: None,
            paused: false,
            min_accept_epoch: 1,
            last_admitted_epoch: 0,
            rejected_at_admission: 0,
        }
    }
}

/// Non-blocking latest-wins admission slot used by `Provider::receive_audio`.
///
/// Enforces pause state and `min_accept_epoch` fencing synchronously at
/// admission time: stale/paused streams are immediately stopped and never
/// parked in the slot, and a newer valid `audio_epoch` immediately replaces
/// any older unaccepted stream without awaiting the viewer.
pub(super) struct LatestAudioSlot {
    state: Mutex<LatestAudioSlotState>,
    notify: Notify,
    closed: AtomicBool,
}

impl Default for LatestAudioSlot {
    fn default() -> Self {
        Self {
            state: Mutex::new(LatestAudioSlotState::default()),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
        }
    }
}

impl LatestAudioSlot {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn set_paused(&self, paused: bool) -> u64 {
        let dropped = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.paused = paused;
            if paused {
                if guard.last_admitted_epoch > 0 {
                    guard.min_accept_epoch = guard
                        .min_accept_epoch
                        .max(guard.last_admitted_epoch.saturating_add(1));
                }
                let taken = guard.pending.take();
                if taken.is_some() {
                    guard.rejected_at_admission = guard.rejected_at_admission.saturating_add(1);
                }
                taken
            } else {
                None
            }
        };
        if let Some(mut stale) = dropped {
            stale.stop(AUDIO_RESET_DISABLED);
            1
        } else {
            0
        }
    }

    pub(super) fn set_min_epoch(&self, min_epoch: u64) -> u64 {
        let dropped = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if min_epoch > guard.min_accept_epoch {
                guard.min_accept_epoch = min_epoch;
            }
            if guard
                .pending
                .as_ref()
                .is_some_and(|cur| cur.header.audio_epoch < guard.min_accept_epoch)
            {
                guard.rejected_at_admission = guard.rejected_at_admission.saturating_add(1);
                guard.pending.take()
            } else {
                None
            }
        };
        if let Some(mut stale) = dropped {
            stale.stop(AUDIO_RESET_STOPPED);
            1
        } else {
            0
        }
    }

    pub(super) fn take_admission_rejections(&self) -> u64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let count = guard.rejected_at_admission;
        guard.rejected_at_admission = 0;
        count
    }

    /// Synchronously installs `incoming` if unpaused and its epoch meets the
    /// slot's fence and beats any queued stream; otherwise immediately stops
    /// the rejected/superseded stream.
    pub(super) fn push(&self, mut incoming: IncomingAudio) -> bool {
        if self.closed.load(Ordering::Acquire) {
            incoming.stop(AUDIO_RESET_STOPPED);
            return false;
        }
        let (accepted, displaced, stop_code) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::Acquire) {
                (false, Some(incoming), AUDIO_RESET_STOPPED)
            } else if guard.paused {
                guard.rejected_at_admission = guard.rejected_at_admission.saturating_add(1);
                (false, Some(incoming), AUDIO_RESET_DISABLED)
            } else if incoming.header.audio_epoch == 0
                || incoming.header.audio_epoch < guard.min_accept_epoch
            {
                guard.rejected_at_admission = guard.rejected_at_admission.saturating_add(1);
                (false, Some(incoming), AUDIO_RESET_STOPPED)
            } else if let Some(existing) = guard.pending.as_ref() {
                if incoming.header.audio_epoch > existing.header.audio_epoch {
                    guard.last_admitted_epoch =
                        guard.last_admitted_epoch.max(incoming.header.audio_epoch);
                    (true, guard.pending.replace(incoming), AUDIO_RESET_STOPPED)
                } else {
                    guard.rejected_at_admission = guard.rejected_at_admission.saturating_add(1);
                    (false, Some(incoming), AUDIO_RESET_STOPPED)
                }
            } else {
                guard.last_admitted_epoch =
                    guard.last_admitted_epoch.max(incoming.header.audio_epoch);
                guard.pending = Some(incoming);
                (true, None, AUDIO_RESET_STOPPED)
            }
        };
        if let Some(mut stale) = displaced {
            stale.stop(stop_code);
        }
        if accepted {
            self.notify.notify_one();
        }
        accepted
    }

    pub(super) fn take(&self) -> Option<IncomingAudio> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.paused {
            return None;
        }
        guard.pending.take()
    }

    /// Stops and removes any queued stream whose epoch is strictly below `min_epoch`.
    pub(super) fn discard_below(&self, min_epoch: u64) -> u64 {
        self.set_min_epoch(min_epoch)
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let stale = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .take();
        if let Some(mut stale) = stale {
            stale.stop(AUDIO_RESET_STOPPED);
        }
        self.notify.notify_waiters();
    }

    pub(super) async fn recv(&self) -> Option<IncomingAudio> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(incoming) = self.take() {
                return Some(incoming);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AudioControlEvent {
    Reset {
        audio_epoch: u64,
        reason: AudioResetReason,
    },
    State {
        state: AudioHostState,
        host_muted: bool,
    },
}

/// Applies host audio control updates to `LatestAudioSlot` in the session control
/// demultiplexer, strictly gated by the viewer's current local `audio_enabled`
/// intent so a delayed `DisabledByViewer` cannot pause an already re-enabled
/// viewer and `ViewerResumed` / active states unpause the admission slot promptly.
pub(super) fn apply_demux_audio_control(
    slot: &LatestAudioSlot,
    event: AudioControlEvent,
    viewer_enabled: bool,
) {
    match event {
        AudioControlEvent::Reset {
            audio_epoch,
            reason,
        } => {
            let _ = slot.set_min_epoch(audio_epoch);
            if reason == AudioResetReason::ViewerResumed && viewer_enabled {
                let _ = slot.set_paused(false);
            }
        }
        AudioControlEvent::State { state, .. } => match state.viewer_effect(viewer_enabled) {
            wire::ViewerAudioEffect::Pause => {
                slot.set_paused(true);
            }
            wire::ViewerAudioEffect::Resume => {
                slot.set_paused(false);
            }
            wire::ViewerAudioEffect::Ignore | wire::ViewerAudioEffect::Unavailable => {}
        },
    }
}

/// Keep the latest reset and the latest transition of each state class in
/// arrival order. In particular, a live update cannot erase a pending retirement.
#[derive(Default)]
pub(super) struct AudioControlMailbox {
    pending: Mutex<VecDeque<AudioControlEvent>>,
    notify: Notify,
}

impl AudioControlEvent {
    fn class(self) -> u8 {
        match self {
            Self::Reset { .. } => 0,
            Self::State {
                state: AudioHostState::DisabledByViewer,
                ..
            } => 1,
            Self::State {
                state: AudioHostState::Unavailable,
                ..
            } => 2,
            Self::State { .. } => 3,
        }
    }
}

impl AudioControlMailbox {
    pub(super) fn push(&self, event: AudioControlEvent) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let AudioControlEvent::Reset { audio_epoch, .. } = event
            && pending.iter().any(|previous| {
                matches!(previous,
                AudioControlEvent::Reset { audio_epoch: epoch, .. } if *epoch >= audio_epoch)
            })
        {
            return;
        }
        pending.retain(|previous| previous.class() != event.class());
        pending.push_back(event);
        drop(pending);
        self.notify.notify_one();
    }

    async fn recv(&self) -> AudioControlEvent {
        loop {
            if let Some(event) = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
            {
                return event;
            }
            self.notify.notified().await;
        }
    }
}

/// Outcome of attempting to send one `AudioFrame` on [`AudioStreamSender`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioSendOutcome {
    /// Frame written on the active `priority = 1` audio stream.
    Sent { audio_epoch: u64 },
    /// Audio is currently disabled by viewer or unavailable on host; frame dropped cleanly.
    Paused,
    /// Audio stream exceeded its send backlog / queued-age budget or errored; old
    /// stream was reset, queued stale frames were discarded, and `audio_epoch`
    /// advanced to `new_epoch` without touching video.
    ResetBacklog { new_epoch: u64 },
    /// Session was cancelled / revoked; audio stream stopped immediately.
    Cancelled,
}

/// Events yielded by [`AudioStreamReceiver::next_event`] on the viewer side.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ViewerAudioEvent {
    /// One validated Opus packet or silence heartbeat on `audio_epoch`.
    Frame { audio_epoch: u64, frame: AudioFrame },
    /// Host reset the audio stream to a higher `audio_epoch` (independent from video).
    EpochReset {
        audio_epoch: u64,
        reason: Option<AudioResetReason>,
    },
    /// Host reported a mid-session audio availability or local-mute change.
    StateChanged {
        state: AudioHostState,
        host_muted: bool,
    },
}

/// Pending work for the render thread. Host state is a session snapshot, so
/// it survives an epoch change; only queued frames belong to the retired epoch.
#[cfg(any(windows, test))]
pub(super) struct AudioRenderHandoff {
    epoch: u64,
    reset: Option<(ViewerAudioEvent, Instant)>,
    host_state: Option<(ViewerAudioEvent, Instant)>,
    frames: VecDeque<(ViewerAudioEvent, Instant)>,
    dropped: bool,
}

#[cfg(any(windows, test))]
impl AudioRenderHandoff {
    const FRAME_CAPACITY: usize = 8;

    pub(super) fn new(epoch: u64) -> Self {
        Self {
            epoch,
            reset: None,
            host_state: None,
            frames: VecDeque::with_capacity(Self::FRAME_CAPACITY),
            dropped: false,
        }
    }

    pub(super) fn push(&mut self, event: ViewerAudioEvent, arrived_at: Instant) {
        match event {
            ViewerAudioEvent::EpochReset { audio_epoch, .. } => {
                if audio_epoch > self.epoch {
                    self.epoch = audio_epoch;
                    self.frames.clear();
                    self.dropped = false;
                    self.reset = Some((event, arrived_at));
                }
            }
            ViewerAudioEvent::StateChanged { .. } => {
                self.host_state = Some((event, arrived_at));
            }
            ViewerAudioEvent::Frame { audio_epoch, .. } => {
                if audio_epoch == self.epoch {
                    if self.frames.len() == Self::FRAME_CAPACITY {
                        self.dropped = true;
                        self.frames.pop_front();
                    }
                    self.frames.push_back((event, arrived_at));
                }
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.reset.is_none() && self.host_state.is_none() && self.frames.is_empty()
    }

    pub(super) fn drain_into(&mut self, batch: &mut Vec<(ViewerAudioEvent, Instant)>) {
        batch.extend(self.reset.take());
        batch.extend(self.host_state.take());
        let now = Instant::now();
        while self.frames.front().is_some_and(|(_, at)| {
            now.saturating_duration_since(*at) >= DEFAULT_AUDIO_BACKLOG_BUDGET
        }) {
            self.frames.pop_front();
            self.dropped = true;
        }
        if self.dropped
            && let Some((ViewerAudioEvent::Frame { frame, .. }, _)) = self.frames.front_mut()
        {
            frame.flags |= AUDIO_FLAG_DISCONTINUITY;
            self.dropped = false;
        }
        batch.extend(self.frames.drain(..));
    }
}

struct AudioStreamWriter {
    writer: DataWriter,
    _lease: MemberStreamLease,
}

impl AudioStreamWriter {
    fn reset(&mut self, code: u32) {
        self.writer.reset(code);
    }
}

/// Cancellation-safe reader delegating header decoding and validation directly
/// to [`AudioFrame::decode_header`] in `desktop_stream_wire`.
struct AudioStreamReader {
    reader: DataReader,
    _transport: ServiceTransport,
    header: [u8; AUDIO_FRAME_HEADER_BYTES],
    header_read: usize,
    payload: Option<Vec<u8>>,
    payload_read: usize,
}

impl AudioStreamReader {
    fn new(reader: DataReader, transport: ServiceTransport) -> Self {
        Self {
            reader,
            _transport: transport,
            header: [0u8; AUDIO_FRAME_HEADER_BYTES],
            header_read: 0,
            payload: None,
            payload_read: 0,
        }
    }

    fn stop(&mut self, code: u32) {
        self.reader.stop(code);
    }

    async fn read_frame(&mut self) -> io::Result<Option<AudioFrame>> {
        while self.header_read < self.header.len() {
            let n = self
                .reader
                .read_raw(&mut self.header[self.header_read..])
                .await?;
            if n == 0 {
                return if self.header_read == 0 {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            self.header_read += n;
        }
        let (seq, timestamp_us, flags, length) = AudioFrame::decode_header(&self.header)?;
        if length == 0 {
            self.header_read = 0;
            self.payload_read = 0;
            return Ok(Some(AudioFrame {
                seq,
                timestamp_us,
                flags,
                payload: Vec::new(),
            }));
        }
        if self.payload.is_none() {
            self.payload = Some(vec![0u8; length]);
        }
        let payload = self.payload.as_mut().expect("payload initialized");
        while self.payload_read < payload.len() {
            let n = self
                .reader
                .read_raw(&mut payload[self.payload_read..])
                .await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.payload_read += n;
        }
        let data = self.payload.take().expect("payload complete");
        self.header_read = 0;
        self.payload_read = 0;
        Ok(Some(AudioFrame {
            seq,
            timestamp_us,
            flags,
            payload: data,
        }))
    }
}

async fn open_audio_stream_cancellable(
    connection: &MemberConnection,
    header: &AudioStreamHeader,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> io::Result<Option<AudioStreamWriter>> {
    let opened = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        stream = tokio::time::timeout_at(
            deadline,
            MemberService::DesktopStreamAudio.open(connection),
        ) => stream.map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "opening desktop audio stream exceeded backlog budget",
            )
        })??,
    };
    let (send, recv, lease) = opened.into_parts();
    let (mut writer, _reader) = DataStream::from_parts(send, recv).split();
    if cancel.is_cancelled() {
        writer.reset(AUDIO_RESET_STOPPED);
        return Ok(None);
    }
    let header_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            writer.reset(AUDIO_RESET_STOPPED);
            return Ok(None);
        }
        written = tokio::time::timeout_at(deadline, wire::write_audio_header(&mut writer, header)) => {
            written.map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "writing desktop audio header exceeded backlog budget",
                )
            })
        }
    };
    match header_result {
        Ok(Ok(())) => {
            if cancel.is_cancelled() {
                writer.reset(AUDIO_RESET_STOPPED);
                return Ok(None);
            }
            Ok(Some(AudioStreamWriter {
                writer,
                _lease: lease,
            }))
        }
        Ok(Err(err)) | Err(err) => {
            writer.reset(AUDIO_RESET_STOPPED);
            Err(err)
        }
    }
}

struct QueuedAudioFrame {
    frame: AudioFrame,
    enqueued_at: Instant,
    reply: Option<oneshot::Sender<io::Result<AudioSendOutcome>>>,
}

struct AudioFrameQueue {
    frames: Mutex<VecDeque<QueuedAudioFrame>>,
    notify: Notify,
    closed: AtomicBool,
}

impl Default for AudioFrameQueue {
    fn default() -> Self {
        Self {
            frames: Mutex::new(VecDeque::with_capacity(AUDIO_QUEUE_CAPACITY)),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
        }
    }
}

impl AudioFrameQueue {
    fn push(
        &self,
        item: QueuedAudioFrame,
        backlog_signal: &BacklogSignal,
    ) -> Option<QueuedAudioFrame> {
        if self.closed.load(Ordering::Acquire) {
            if let Some(reply) = item.reply {
                let _ = reply.send(Ok(AudioSendOutcome::Cancelled));
            }
            return None;
        }
        let evicted = {
            let mut guard = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::Acquire) {
                if let Some(reply) = item.reply {
                    let _ = reply.send(Ok(AudioSendOutcome::Cancelled));
                }
                return None;
            }
            let evicted = if guard.len() >= AUDIO_QUEUE_CAPACITY {
                guard.pop_front()
            } else {
                None
            };
            guard.push_back(item);
            evicted
        };
        if evicted.is_some() {
            backlog_signal.signal();
        }
        self.notify.notify_one();
        evicted
    }

    fn drain_with(&self, outcome: AudioSendOutcome) -> u64 {
        let drained: Vec<QueuedAudioFrame> = {
            let mut guard = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).collect()
        };
        let count = drained.len() as u64;
        for item in drained {
            if let Some(reply) = item.reply {
                let _ = reply.send(Ok(outcome));
            }
        }
        count
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.drain_with(AudioSendOutcome::Cancelled);
        self.notify.notify_waiters();
    }

    async fn pop(&self) -> Option<QueuedAudioFrame> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut guard = self.frames.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(item) = guard.pop_front() {
                    return Some(item);
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

enum SenderCommand {
    WaitReady {
        reply: oneshot::Sender<io::Result<bool>>,
    },
    SyncSettings {
        reply: oneshot::Sender<io::Result<bool>>,
    },
    UpdateHostState {
        state: AudioHostState,
        host_muted: bool,
        reply: oneshot::Sender<io::Result<()>>,
    },
    ResetEpoch {
        reason: AudioResetReason,
        reply: oneshot::Sender<io::Result<u64>>,
    },
    SetBacklogBudget(Duration),
}

struct AudioSenderShared {
    audio_epoch: AtomicU64,
    enabled: AtomicBool,
    host_state: Mutex<AudioHostState>,
    host_muted: AtomicBool,
    resets: AtomicU64,
    sent_frames: AtomicU64,
    dropped_stale_frames: AtomicU64,
}

struct AudioSenderWorker {
    connection: MemberConnection,
    session_id: u64,
    audio_epoch: u64,
    enabled: bool,
    host_state: AudioHostState,
    host_muted: bool,
    ready: bool,
    backlog_budget: Duration,
    backlog_signal: BacklogSignal,
    cancel: CancellationToken,
    ready_rx: watch::Receiver<bool>,
    settings_rx: watch::Receiver<StreamSettings>,
    control_tx: HostControlSender,
    queue: Arc<AudioFrameQueue>,
    cmd_rx: mpsc::UnboundedReceiver<SenderCommand>,
    shared: Arc<AudioSenderShared>,
    host_status: Arc<Mutex<Option<(AudioHostState, bool)>>>,
    writer: Option<AudioStreamWriter>,
    needs_discontinuity: bool,
    pending_ready_waiters: Vec<oneshot::Sender<io::Result<bool>>>,
}

impl AudioSenderWorker {
    fn eligible(&self) -> bool {
        self.ready
            && self.enabled
            && self.host_state.active()
            && self.settings_rx.borrow().audio_enabled
    }

    async fn wait_backlog(signal: &BacklogSignal) {
        loop {
            if signal.take() {
                return;
            }
            signal.notified().await;
        }
    }

    fn flush_ready_waiters(&mut self, ready: bool) {
        for waiter in self.pending_ready_waiters.drain(..) {
            let _ = waiter.send(Ok(ready));
        }
    }

    async fn run(mut self) {
        if self.ready && !self.cancel.is_cancelled() {
            let _ = self.sync_settings().await;
        }
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break,
                changed = self.ready_rx.changed(), if !self.ready => {
                    match changed {
                        Ok(()) => {
                            if *self.ready_rx.borrow_and_update() {
                                self.ready = true;
                                self.flush_ready_waiters(true);
                                let _ = self.sync_settings().await;
                            }
                        }
                        Err(_) => break,
                    }
                }
                changed = self.settings_rx.changed(), if self.ready => {
                    if changed.is_err() {
                        break;
                    }
                    let _ = self.sync_settings().await;
                }
                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    self.handle_command(cmd).await;
                }
                _ = Self::wait_backlog(&self.backlog_signal), if self.ready => {
                    if self.eligible() {
                        let _ = self
                            .reset_epoch_and_discard_queued(
                                AudioResetReason::SendBacklog,
                                AUDIO_RESET_BACKLOG,
                            )
                            .await;
                    }
                }
                queued = self.queue.pop(), if self.ready => {
                    let Some(queued) = queued else {
                        break;
                    };
                    self.process_frame(queued).await;
                }
            }
        }
        if let Some(mut writer) = self.writer.take() {
            writer.reset(AUDIO_RESET_STOPPED);
        }
        self.queue.close();
        self.flush_ready_waiters(false);
    }

    async fn handle_command(&mut self, cmd: SenderCommand) {
        match cmd {
            SenderCommand::WaitReady { reply } => {
                if self.cancel.is_cancelled() {
                    let _ = reply.send(Ok(false));
                } else if self.ready {
                    let _ = reply.send(Ok(true));
                } else {
                    self.pending_ready_waiters.push(reply);
                }
            }
            SenderCommand::SyncSettings { reply } => {
                let res = self.sync_settings().await;
                let _ = reply.send(res);
            }
            SenderCommand::UpdateHostState {
                state,
                host_muted,
                reply,
            } => {
                let res = self.update_host_state(state, host_muted).await;
                let _ = reply.send(res);
            }
            SenderCommand::ResetEpoch { reason, reply } => {
                let code = match reason {
                    AudioResetReason::SendBacklog => AUDIO_RESET_BACKLOG,
                    AudioResetReason::ViewerResumed => AUDIO_RESET_DISABLED,
                    AudioResetReason::DeviceChanged => AUDIO_RESET_DEVICE_CHANGED,
                };
                let res = async {
                    let before = self.audio_epoch;
                    self.sync_settings().await?;
                    if self.audio_epoch != before {
                        return Ok(self.audio_epoch);
                    }
                    self.reset_epoch_and_discard_queued(reason, code).await
                }
                .await;
                let _ = reply.send(res);
            }
            SenderCommand::SetBacklogBudget(budget) => {
                self.backlog_budget = budget;
            }
        }
    }

    async fn sync_settings(&mut self) -> io::Result<bool> {
        let desired = self.settings_rx.borrow_and_update().audio_enabled;
        if desired == self.enabled {
            return Ok(self.enabled);
        }
        if !desired {
            self.enabled = false;
            self.shared.enabled.store(false, Ordering::Release);
            *self.host_status.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((AudioHostState::DisabledByViewer, self.host_muted));
            if let Some(mut writer) = self.writer.take() {
                writer.reset(AUDIO_RESET_DISABLED);
            }
            self.backlog_signal.take();
            let _ = self.queue.drain_with(AudioSendOutcome::Paused);
            if self.ready {
                let _ = self
                    .control_tx
                    .send_cancellable(
                        &self.cancel,
                        HostControl::AudioState {
                            state: AudioHostState::DisabledByViewer,
                            // Report actual host_muted honestly even while viewer paused audio.
                            host_muted: self.host_muted,
                        },
                    )
                    .await?;
            }
        } else {
            self.enabled = true;
            self.shared.enabled.store(true, Ordering::Release);
            *self.host_status.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((self.host_state, self.host_muted));
            if self.ready {
                if self.eligible() {
                    let _ = self
                        .reset_epoch_and_discard_queued(
                            AudioResetReason::ViewerResumed,
                            AUDIO_RESET_DISABLED,
                        )
                        .await?;
                }
                let _ = self
                    .control_tx
                    .send_cancellable(
                        &self.cancel,
                        HostControl::AudioState {
                            state: self.host_state,
                            host_muted: self.host_muted,
                        },
                    )
                    .await?;
            }
        }
        Ok(self.enabled)
    }

    async fn update_host_state(
        &mut self,
        state: AudioHostState,
        host_muted: bool,
    ) -> io::Result<()> {
        let before = self.audio_epoch;
        let prev = self.host_state;
        self.host_state = state;
        self.host_muted = host_muted;
        *self
            .shared
            .host_state
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = state;
        self.shared.host_muted.store(host_muted, Ordering::Release);
        *self.host_status.lock().unwrap_or_else(|e| e.into_inner()) = Some((
            if self.enabled {
                state
            } else {
                AudioHostState::DisabledByViewer
            },
            host_muted,
        ));
        if !state.active() {
            // The receiver retires even an unused epoch on Unavailable.
            self.needs_discontinuity = false;
            self.backlog_signal.take();
            if let Some(mut writer) = self.writer.take() {
                writer.reset(AUDIO_RESET_DEVICE_CHANGED);
            }
            let _ = self.queue.drain_with(AudioSendOutcome::Paused);
        }
        if !self.ready {
            if *self.ready_rx.borrow_and_update() {
                self.ready = true;
                self.flush_ready_waiters(true);
                let _ = self.sync_settings().await?;
            } else {
                loop {
                    tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => return Ok(()),
                        changed = self.ready_rx.changed() => match changed {
                            Ok(()) => {
                                if *self.ready_rx.borrow_and_update() {
                                    self.ready = true;
                                    self.flush_ready_waiters(true);
                                    let _ = self.sync_settings().await?;
                                    break;
                                }
                            }
                            Err(_) => return Ok(()),
                        },
                    }
                }
            }
        }
        self.sync_settings().await?;
        if !prev.active() && self.eligible() && self.audio_epoch == before {
            let _ = self
                .reset_epoch_and_discard_queued(
                    AudioResetReason::DeviceChanged,
                    AUDIO_RESET_DEVICE_CHANGED,
                )
                .await?;
        }
        let published_state = if self.enabled {
            state
        } else {
            AudioHostState::DisabledByViewer
        };
        let _ = self
            .control_tx
            .send_cancellable(
                &self.cancel,
                HostControl::AudioState {
                    state: published_state,
                    // Always report actual host_muted independently of viewer audio_enabled.
                    host_muted: self.host_muted,
                },
            )
            .await?;
        Ok(())
    }

    async fn reset_epoch_and_discard_queued(
        &mut self,
        reason: AudioResetReason,
        code: u32,
    ) -> io::Result<u64> {
        let unopened = self.writer.is_none();
        if let Some(mut old) = self.writer.take() {
            old.reset(code);
        }
        let _ = self.backlog_signal.take();
        if !self.eligible() {
            self.queue.drain_with(AudioSendOutcome::Paused);
            return Ok(self.audio_epoch);
        }
        // A recovery/resume already advertised an unused replacement. A device
        // change before its first packet invalidates samples, not the epoch.
        if reason == AudioResetReason::DeviceChanged && self.needs_discontinuity && unopened {
            self.queue.drain_with(AudioSendOutcome::ResetBacklog {
                new_epoch: self.audio_epoch,
            });
            return Ok(self.audio_epoch);
        }
        self.audio_epoch = self
            .audio_epoch
            .checked_add(1)
            .ok_or_else(|| io::Error::other("audio epoch exhausted"))?;
        self.shared
            .audio_epoch
            .store(self.audio_epoch, Ordering::Release);
        self.needs_discontinuity = true;
        self.shared.resets.fetch_add(1, Ordering::Release);
        let dropped = self.queue.drain_with(AudioSendOutcome::ResetBacklog {
            new_epoch: self.audio_epoch,
        });
        if dropped > 0 {
            self.shared
                .dropped_stale_frames
                .fetch_add(dropped, Ordering::Release);
        }
        let _ = self
            .control_tx
            .send_cancellable(
                &self.cancel,
                HostControl::AudioReset {
                    audio_epoch: self.audio_epoch,
                    reason,
                },
            )
            .await?;
        Ok(self.audio_epoch)
    }

    async fn process_frame(&mut self, queued: QueuedAudioFrame) {
        let QueuedAudioFrame {
            mut frame,
            enqueued_at,
            reply,
        } = queued;
        let send_reply = |reply: Option<oneshot::Sender<io::Result<AudioSendOutcome>>>,
                          value: io::Result<AudioSendOutcome>| {
            if let Some(tx) = reply {
                let _ = tx.send(value);
            }
        };

        if self.cancel.is_cancelled() {
            if let Some(mut writer) = self.writer.take() {
                writer.reset(AUDIO_RESET_STOPPED);
            }
            send_reply(reply, Ok(AudioSendOutcome::Cancelled));
            return;
        }
        if let Err(err) = self.sync_settings().await {
            send_reply(reply, Err(err));
            return;
        }
        if !self.eligible() {
            let _ = self.queue.drain_with(AudioSendOutcome::Paused);
            send_reply(reply, Ok(AudioSendOutcome::Paused));
            return;
        }
        if self.backlog_signal.take() || enqueued_at.elapsed() >= self.backlog_budget {
            let res = self
                .reset_epoch_and_discard_queued(AudioResetReason::SendBacklog, AUDIO_RESET_BACKLOG)
                .await
                .map(|new_epoch| AudioSendOutcome::ResetBacklog { new_epoch });
            send_reply(reply, res);
            return;
        }

        let Some(initial_remaining) = self.backlog_budget.checked_sub(enqueued_at.elapsed()) else {
            let res = self
                .reset_epoch_and_discard_queued(AudioResetReason::SendBacklog, AUDIO_RESET_BACKLOG)
                .await
                .map(|new_epoch| AudioSendOutcome::ResetBacklog { new_epoch });
            send_reply(reply, res);
            return;
        };
        let frame_deadline = tokio::time::Instant::now() + initial_remaining;

        if self.writer.is_none() {
            if self.audio_epoch == 0 {
                self.audio_epoch = 1;
                self.shared.audio_epoch.store(1, Ordering::Release);
            }
            let header = AudioStreamHeader {
                session_id: self.session_id,
                audio_epoch: self.audio_epoch,
            };
            match open_audio_stream_cancellable(
                &self.connection,
                &header,
                &self.cancel,
                frame_deadline,
            )
            .await
            {
                Ok(Some(writer)) => self.writer = Some(writer),
                Ok(None) => {
                    send_reply(reply, Ok(AudioSendOutcome::Cancelled));
                    return;
                }
                Err(_) => {
                    if self.cancel.is_cancelled() {
                        send_reply(reply, Ok(AudioSendOutcome::Cancelled));
                        return;
                    }
                    let res = self
                        .reset_epoch_and_discard_queued(
                            AudioResetReason::SendBacklog,
                            AUDIO_RESET_BACKLOG,
                        )
                        .await
                        .map(|new_epoch| AudioSendOutcome::ResetBacklog { new_epoch });
                    send_reply(reply, res);
                    return;
                }
            }
        }

        if enqueued_at.elapsed() >= self.backlog_budget {
            let res = self
                .reset_epoch_and_discard_queued(AudioResetReason::SendBacklog, AUDIO_RESET_BACKLOG)
                .await
                .map(|new_epoch| AudioSendOutcome::ResetBacklog { new_epoch });
            send_reply(reply, res);
            return;
        }

        if self.needs_discontinuity {
            frame.flags |= AUDIO_FLAG_DISCONTINUITY;
        }

        enum WriteOutcome {
            Sent,
            Backlog,
            Disabled,
            Cancelled,
        }

        let outcome = {
            let writer = self.writer.as_mut().expect("audio writer opened");
            let settings_rx = &mut self.settings_rx;
            let cancel = &self.cancel;
            let backlog_signal = &self.backlog_signal;
            let wait_disabled = async {
                loop {
                    if settings_rx.changed().await.is_err() {
                        return false;
                    }
                    if !settings_rx.borrow().audio_enabled {
                        return true;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => WriteOutcome::Cancelled,
                disabled = wait_disabled => if disabled {
                    WriteOutcome::Disabled
                } else {
                    WriteOutcome::Cancelled
                },
                _ = Self::wait_backlog(backlog_signal) => WriteOutcome::Backlog,
                _ = tokio::time::sleep_until(frame_deadline) => WriteOutcome::Backlog,
                written = wire::write_audio_frame(&mut writer.writer, &frame) => match written {
                    Ok(()) => WriteOutcome::Sent,
                    Err(_) => WriteOutcome::Backlog,
                },
            }
        };

        match outcome {
            WriteOutcome::Sent => {
                self.needs_discontinuity = false;
                self.shared.sent_frames.fetch_add(1, Ordering::Release);
                send_reply(
                    reply,
                    Ok(AudioSendOutcome::Sent {
                        audio_epoch: self.audio_epoch,
                    }),
                );
            }
            WriteOutcome::Backlog => {
                if self.cancel.is_cancelled() {
                    if let Some(mut writer) = self.writer.take() {
                        writer.reset(AUDIO_RESET_STOPPED);
                    }
                    send_reply(reply, Ok(AudioSendOutcome::Cancelled));
                    return;
                }
                let res = self
                    .reset_epoch_and_discard_queued(
                        AudioResetReason::SendBacklog,
                        AUDIO_RESET_BACKLOG,
                    )
                    .await
                    .map(|new_epoch| AudioSendOutcome::ResetBacklog { new_epoch });
                send_reply(reply, res);
            }
            WriteOutcome::Disabled => {
                // An in-flight `write_audio_frame` was interrupted by a pause signal and
                // may have written partial bytes on the wire. Always reset and retire the
                // writer unconditionally before re-reading settings so a rapid re-enable
                // can never append a new frame onto a corrupted partial record.
                if let Some(mut writer) = self.writer.take() {
                    writer.reset(AUDIO_RESET_DISABLED);
                }
                self.needs_discontinuity = true;
                let res = if self.settings_rx.borrow_and_update().audio_enabled {
                    // Rapid disable -> enable happened before sync_settings saw false:
                    // advance epoch so the peer receives a clean fresh stream.
                    self.reset_epoch_and_discard_queued(
                        AudioResetReason::ViewerResumed,
                        AUDIO_RESET_DISABLED,
                    )
                    .await
                    .map(|_| AudioSendOutcome::Paused)
                } else {
                    self.sync_settings().await.map(|_| AudioSendOutcome::Paused)
                };
                send_reply(reply, res);
            }
            WriteOutcome::Cancelled => {
                if let Some(mut writer) = self.writer.take() {
                    writer.reset(AUDIO_RESET_STOPPED);
                }
                send_reply(reply, Ok(AudioSendOutcome::Cancelled));
            }
        }
    }
}

/// Host-side decoupled resettable audio sender bound to `(session_id, audio_epoch)`.
///
/// Runs a session-scoped background writer task on `MemberService::DesktopStreamAudio`
/// (`priority = 1`) so that:
/// - Session revocation (`Service::DesktopStream`) immediately resets/tears down the
///   active audio stream even when the producer is idle.
/// - Queued frame age + write stall strictly obey the `150 ms` backlog budget,
///   discarding queued stale frames on reset and never touching video `media_epoch`.
/// - Control messages (`AudioReset`, `AudioState`) flow through `HostSession`'s single
///   control writer without lock-guarded partial writes.
pub struct AudioStreamSender {
    session_id: u64,
    backlog_signal: BacklogSignal,
    queue: Arc<AudioFrameQueue>,
    cmd_tx: mpsc::UnboundedSender<SenderCommand>,
    shared: Arc<AudioSenderShared>,
    cancel: CancellationToken,
    _drop_guard: DropGuard,
}

impl AudioStreamSender {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        connection: MemberConnection,
        session_id: u64,
        initial_audio_epoch: u64,
        initial_host_state: AudioHostState,
        initial_host_muted: bool,
        host_status: Arc<Mutex<Option<(AudioHostState, bool)>>>,
        session_done: CancellationToken,
        ready_rx: watch::Receiver<bool>,
        settings_rx: watch::Receiver<StreamSettings>,
        control_tx: HostControlSender,
    ) -> Self {
        let enabled = settings_rx.borrow().audio_enabled;
        let ready = *ready_rx.borrow();
        let worker_cancel = session_done.child_token();
        let drop_guard = worker_cancel.clone().drop_guard();
        let backlog_signal = BacklogSignal::default();
        let queue = Arc::new(AudioFrameQueue::default());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(AudioSenderShared {
            audio_epoch: AtomicU64::new(initial_audio_epoch),
            enabled: AtomicBool::new(enabled),
            host_state: Mutex::new(initial_host_state),
            host_muted: AtomicBool::new(initial_host_muted),
            resets: AtomicU64::new(0),
            sent_frames: AtomicU64::new(0),
            dropped_stale_frames: AtomicU64::new(0),
        });
        let worker = AudioSenderWorker {
            connection,
            session_id,
            audio_epoch: initial_audio_epoch,
            enabled,
            host_state: initial_host_state,
            host_muted: initial_host_muted,
            ready,
            backlog_budget: DEFAULT_AUDIO_BACKLOG_BUDGET,
            backlog_signal: backlog_signal.clone(),
            cancel: worker_cancel.clone(),
            ready_rx,
            settings_rx,
            control_tx,
            queue: queue.clone(),
            cmd_rx,
            shared: shared.clone(),
            host_status,
            writer: None,
            needs_discontinuity: false,
            pending_ready_waiters: Vec::new(),
        };
        tokio::spawn(worker.run());
        Self {
            session_id,
            backlog_signal,
            queue,
            cmd_tx,
            shared,
            cancel: worker_cancel,
            _drop_guard: drop_guard,
        }
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn audio_epoch(&self) -> u64 {
        self.shared.audio_epoch.load(Ordering::Acquire)
    }

    pub fn is_enabled(&self) -> bool {
        self.shared.enabled.load(Ordering::Acquire)
    }

    pub fn host_state(&self) -> AudioHostState {
        *self
            .shared
            .host_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn host_muted(&self) -> bool {
        self.shared.host_muted.load(Ordering::Acquire)
    }

    pub fn resets(&self) -> u64 {
        self.shared.resets.load(Ordering::Acquire)
    }

    pub fn sent_frames(&self) -> u64 {
        self.shared.sent_frames.load(Ordering::Acquire)
    }

    pub fn dropped_stale_frames(&self) -> u64 {
        self.shared.dropped_stale_frames.load(Ordering::Acquire)
    }

    pub fn backlog_signal(&self) -> BacklogSignal {
        self.backlog_signal.clone()
    }

    pub fn set_backlog_budget(&mut self, budget: Duration) {
        let _ = self.cmd_tx.send(SenderCommand::SetBacklogBudget(budget));
    }

    /// Waits until `HostReady` has been sent on the control stream (or returns
    /// `Ok(false)` if the session was cancelled/revoked).
    pub async fn wait_ready(&mut self) -> io::Result<bool> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SenderCommand::WaitReady { reply: tx })
            .is_err()
        {
            return Ok(false);
        }
        rx.await.unwrap_or(Ok(false))
    }

    /// Synchronizes any pending `ViewerControl::UpdateSettings { audio_enabled }` change.
    pub async fn sync_settings(&mut self) -> io::Result<bool> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SenderCommand::SyncSettings { reply: tx })
            .is_err()
        {
            return Ok(false);
        }
        rx.await.unwrap_or(Ok(false))
    }

    /// Publishes a mid-session host audio device or local-mute change over the
    /// `priority = 2` control stream without disrupting video.
    pub async fn update_host_state(
        &mut self,
        state: AudioHostState,
        host_muted: bool,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SenderCommand::UpdateHostState {
                state,
                host_muted,
                reply: tx,
            })
            .is_err()
        {
            return Ok(());
        }
        rx.await.unwrap_or(Ok(()))
    }

    /// Discard stale capture work. Only an active track announces a replacement
    /// on the control stream; otherwise the returned wire epoch is unchanged.
    pub async fn reset_epoch(&mut self, reason: AudioResetReason) -> io::Result<u64> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SenderCommand::ResetEpoch { reason, reply: tx })
            .is_err()
        {
            return Ok(self.audio_epoch());
        }
        rx.await.unwrap_or_else(|_| Ok(self.audio_epoch()))
    }

    /// Enqueues a validated `AudioFrame` stamped with `enqueued_at` onto the
    /// bounded outbound queue without awaiting write completion.
    pub fn enqueue_frame_at(
        &self,
        frame: AudioFrame,
        enqueued_at: Instant,
    ) -> io::Result<oneshot::Receiver<io::Result<AudioSendOutcome>>> {
        frame.validate()?;
        let (tx, rx) = oneshot::channel();
        if self.cancel.is_cancelled() {
            let _ = tx.send(Ok(AudioSendOutcome::Cancelled));
            return Ok(rx);
        }
        if !self.is_enabled() || !self.host_state().active() {
            let _ = tx.send(Ok(AudioSendOutcome::Paused));
            return Ok(rx);
        }
        self.queue_validated(frame, enqueued_at, Some(tx));
        Ok(rx)
    }

    /// Queue a frame without waiting for a send receipt. The backlog budget
    /// starts at `enqueued_at`; inactive or cancelled tracks discard valid frames.
    pub fn enqueue_realtime_at(&self, frame: AudioFrame, enqueued_at: Instant) -> io::Result<()> {
        frame.validate()?;
        if !self.cancel.is_cancelled() && self.is_enabled() && self.host_state().active() {
            self.queue_validated(frame, enqueued_at, None);
        }
        Ok(())
    }

    fn queue_validated(
        &self,
        frame: AudioFrame,
        enqueued_at: Instant,
        reply: Option<oneshot::Sender<io::Result<AudioSendOutcome>>>,
    ) {
        if let Some(evicted) = self.queue.push(
            QueuedAudioFrame {
                frame,
                enqueued_at,
                reply,
            },
            &self.backlog_signal,
        ) {
            self.shared
                .dropped_stale_frames
                .fetch_add(1, Ordering::Release);
            if let Some(evicted_tx) = evicted.reply {
                let _ = evicted_tx.send(Ok(AudioSendOutcome::ResetBacklog {
                    new_epoch: self.audio_epoch().saturating_add(1),
                }));
            }
        }
    }

    /// Enqueues a validated `AudioFrame` stamped with `Instant::now()`.
    pub fn enqueue_frame(
        &self,
        frame: AudioFrame,
    ) -> io::Result<oneshot::Receiver<io::Result<AudioSendOutcome>>> {
        self.enqueue_frame_at(frame, Instant::now())
    }

    /// Sends one Opus frame or silence heartbeat on `MemberService::DesktopStreamAudio`.
    /// Enforces the `150 ms` backlog / queued-age budget; on stall or write error,
    /// resets only the audio stream, discards queued stale frames, and advances `audio_epoch`.
    pub async fn send_frame(&mut self, frame: AudioFrame) -> io::Result<AudioSendOutcome> {
        let rx = self.enqueue_frame(frame)?;
        rx.await.unwrap_or(Ok(AudioSendOutcome::Cancelled))
    }

    /// Drives the audio stream continuously from a channel of encoded `AudioFrame`s
    /// until the channel closes or the session is cancelled/revoked.
    pub async fn serve(mut self, mut frames: mpsc::Receiver<AudioFrame>) -> io::Result<()> {
        if !self.wait_ready().await? {
            return Ok(());
        }
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break,
                frame = frames.recv() => {
                    let Some(frame) = frame else {
                        break;
                    };
                    if matches!(self.send_frame(frame).await?, AudioSendOutcome::Cancelled) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Viewer-side decoupled resettable audio receiver scoped strictly to `(session_id, audio_epoch)`.
///
/// Tracks a strictly monotonic `min_accept_epoch` and local/host pause gate so
/// retired or paused epochs can never re-attach, and receives `AudioReset` /
/// `AudioState` directly from the session's control demultiplexer task
/// independently of whether `ViewerVideo` is being polled.
pub struct AudioStreamReceiver {
    session_id: u64,
    audio_slot: Arc<LatestAudioSlot>,
    control: Arc<AudioControlMailbox>,
    viewer_enabled_rx: watch::Receiver<bool>,
    viewer_enabled_open: bool,
    cancel: CancellationToken,
    cancel_error: Arc<Mutex<Option<io::ErrorKind>>>,
    transport: ServiceTransport,
    current_audio: Option<AudioStreamReader>,
    active_epoch: u64,
    min_accept_epoch: u64,
    emitted_reset_epoch: u64,
    paused: bool,
    host_state: AudioHostState,
    host_muted: bool,
    resets: u64,
    stale_streams_rejected: u64,
    _session_guard: Arc<DropGuard>,
    _registration: Arc<ViewerRegistration>,
}

impl AudioStreamReceiver {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        session_id: u64,
        initial_audio_epoch: u64,
        initial_host_state: AudioHostState,
        initial_host_muted: bool,
        audio_slot: Arc<LatestAudioSlot>,
        control: Arc<AudioControlMailbox>,
        viewer_enabled_rx: watch::Receiver<bool>,
        cancel: CancellationToken,
        cancel_error: Arc<Mutex<Option<io::ErrorKind>>>,
        transport: ServiceTransport,
        session_guard: Arc<DropGuard>,
        registration: Arc<ViewerRegistration>,
    ) -> Self {
        let viewer_enabled = *viewer_enabled_rx.borrow();
        let paused = !viewer_enabled || initial_host_state == AudioHostState::DisabledByViewer;
        let min_accept_epoch = initial_audio_epoch.max(1);
        audio_slot.set_min_epoch(min_accept_epoch);
        audio_slot.set_paused(paused);
        Self {
            session_id,
            audio_slot,
            control,
            viewer_enabled_rx,
            viewer_enabled_open: true,
            cancel,
            cancel_error,
            transport,
            current_audio: None,
            active_epoch: initial_audio_epoch,
            min_accept_epoch,
            emitted_reset_epoch: initial_audio_epoch,
            paused,
            host_state: initial_host_state,
            host_muted: initial_host_muted,
            resets: 0,
            stale_streams_rejected: 0,
            _session_guard: session_guard,
            _registration: registration,
        }
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn active_epoch(&self) -> u64 {
        self.active_epoch
    }

    pub fn min_accept_epoch(&self) -> u64 {
        self.min_accept_epoch
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn host_state(&self) -> AudioHostState {
        self.host_state
    }

    pub fn host_muted(&self) -> bool {
        self.host_muted
    }

    pub fn resets(&self) -> u64 {
        self.resets
    }

    pub fn stale_streams_rejected(&self) -> u64 {
        self.stale_streams_rejected.saturating_add(
            self.audio_slot
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rejected_at_admission,
        )
    }

    fn closed_error(&self) -> io::Error {
        let kind = self
            .cancel_error
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .unwrap_or(io::ErrorKind::BrokenPipe);
        io::Error::new(kind, "desktop audio session closed")
    }

    /// Stops any active stream and advances `min_accept_epoch` strictly past the
    /// retired epoch so no queued/late stream for that epoch can ever re-attach.
    fn retire_current_epoch(&mut self, stop_code: u32) {
        if let Some(mut old) = self.current_audio.take() {
            old.stop(stop_code);
        }
        let next_min = self.active_epoch.saturating_add(1).max(1);
        if next_min > self.min_accept_epoch {
            self.min_accept_epoch = next_min;
        }
        let _ = self.audio_slot.discard_below(self.min_accept_epoch);
        self.stale_streams_rejected = self
            .stale_streams_rejected
            .saturating_add(self.audio_slot.take_admission_rejections());
    }

    /// Reads the next audio event (validated frame, independent `AudioReset`, or
    /// host `AudioState` update) without blocking or depending on `ViewerVideo`.
    pub async fn next_event(&mut self) -> io::Result<ViewerAudioEvent> {
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    if let Some(mut audio) = self.current_audio.take() {
                        audio.stop(AUDIO_RESET_STOPPED);
                    }
                    return Err(self.closed_error());
                }
                _ = self.transport.peer_end() => {
                    if let Some(mut audio) = self.current_audio.take() {
                        audio.stop(AUDIO_RESET_STOPPED);
                    }
                    return Err(self.closed_error());
                }
                changed = self.viewer_enabled_rx.changed(), if self.viewer_enabled_open => {
                    if changed.is_ok() {
                        let enabled = *self.viewer_enabled_rx.borrow_and_update();
                        if !enabled {
                            self.paused = true;
                            self.audio_slot.set_paused(true);
                            self.retire_current_epoch(AUDIO_RESET_DISABLED);
                        } else if self.paused {
                            self.paused = false;
                            self.audio_slot.set_paused(false);
                        }
                    } else {
                        self.viewer_enabled_open = false;
                    }
                }
                control = self.control.recv() => {
                    match control {
                        AudioControlEvent::Reset { audio_epoch, reason } => {
                            if audio_epoch > self.active_epoch {
                                if let Some(mut old) = self.current_audio.take() {
                                    old.stop(AUDIO_RESET_STOPPED);
                                }
                                self.active_epoch = audio_epoch;
                                self.min_accept_epoch = self.min_accept_epoch.max(audio_epoch);
                                let _ = self.audio_slot.discard_below(self.min_accept_epoch);
                                self.stale_streams_rejected = self
                                    .stale_streams_rejected
                                    .saturating_add(self.audio_slot.take_admission_rejections());
                                if reason == AudioResetReason::ViewerResumed
                                    && *self.viewer_enabled_rx.borrow()
                                {
                                    self.paused = false;
                                    let _ = self.audio_slot.set_paused(false);
                                }
                                self.resets = self.resets.saturating_add(1);
                                if audio_epoch > self.emitted_reset_epoch {
                                    self.emitted_reset_epoch = audio_epoch;
                                    return Ok(ViewerAudioEvent::EpochReset {
                                        audio_epoch,
                                        reason: Some(reason),
                                    });
                                }
                            }
                        }
                        AudioControlEvent::State { state, host_muted } => {
                            let viewer_enabled = *self.viewer_enabled_rx.borrow();
                            match state.viewer_effect(viewer_enabled) {
                                wire::ViewerAudioEffect::Ignore => continue,
                                wire::ViewerAudioEffect::Pause => {
                                    self.paused = true;
                                    self.audio_slot.set_paused(true);
                                    self.retire_current_epoch(AUDIO_RESET_DISABLED);
                                }
                                wire::ViewerAudioEffect::Unavailable => {
                                    self.retire_current_epoch(AUDIO_RESET_DEVICE_CHANGED);
                                }
                                wire::ViewerAudioEffect::Resume => {
                                    self.paused = false;
                                    self.audio_slot.set_paused(false);
                                }
                            }
                            self.host_state = state;
                            self.host_muted = host_muted;
                            return Ok(ViewerAudioEvent::StateChanged { state, host_muted });
                        }
                    }
                }
                incoming = self.audio_slot.recv() => {
                    let Some(mut incoming) = incoming else {
                        if let Some(mut old) = self.current_audio.take() {
                            old.stop(AUDIO_RESET_STOPPED);
                        }
                        return Err(self.closed_error());
                    };
                    if self.paused
                        || incoming.header.session_id != self.session_id
                        || incoming.header.audio_epoch == 0
                        || incoming.header.audio_epoch < self.min_accept_epoch
                    {
                        self.stale_streams_rejected = self.stale_streams_rejected.saturating_add(1);
                        incoming.stop(AUDIO_RESET_STOPPED);
                        continue;
                    }
                    if incoming.header.audio_epoch > self.active_epoch {
                        if let Some(mut old) = self.current_audio.take() {
                            old.stop(AUDIO_RESET_STOPPED);
                        }
                        self.active_epoch = incoming.header.audio_epoch;
                        self.min_accept_epoch = self.min_accept_epoch.max(self.active_epoch);
                        self.current_audio = Some(AudioStreamReader::new(
                            incoming.reader,
                            incoming.transport,
                        ));
                        self.resets = self.resets.saturating_add(1);
                        if self.active_epoch > self.emitted_reset_epoch {
                            self.emitted_reset_epoch = self.active_epoch;
                            return Ok(ViewerAudioEvent::EpochReset {
                                audio_epoch: self.active_epoch,
                                reason: None,
                            });
                        }
                    } else if incoming.header.audio_epoch == self.active_epoch
                        && self.current_audio.is_none()
                    {
                        self.current_audio = Some(AudioStreamReader::new(
                            incoming.reader,
                            incoming.transport,
                        ));
                    } else {
                        self.stale_streams_rejected = self.stale_streams_rejected.saturating_add(1);
                        incoming.stop(AUDIO_RESET_STOPPED);
                    }
                }
                frame = async {
                    self.current_audio
                        .as_mut()
                        .expect("guarded by is_some")
                        .read_frame()
                        .await
                }, if self.current_audio.is_some() => {
                    match frame {
                        Ok(Some(frame)) => {
                            return Ok(ViewerAudioEvent::Frame {
                                audio_epoch: self.active_epoch,
                                frame,
                            });
                        }
                        Ok(None) | Err(_) => {
                            // Active audio stream ended or was reset: retire this epoch so
                            // no stale stream for the same epoch can re-attach.
                            self.retire_current_epoch(AUDIO_RESET_STOPPED);
                        }
                    }
                }
            }
        }
    }
}

impl Drop for AudioStreamReceiver {
    fn drop(&mut self) {
        if let Some(mut audio) = self.current_audio.take() {
            audio.stop(AUDIO_RESET_STOPPED);
        }
        self.audio_slot.close();
    }
}

#[derive(Default)]
struct AudioSeqUnwrapper {
    epoch: u64,
    last_wire_seq: Option<u32>,
    last_unwrapped: u64,
}

impl AudioSeqUnwrapper {
    fn reset_epoch(&mut self, epoch: u64) {
        if epoch > self.epoch {
            self.epoch = epoch;
            self.last_wire_seq = None;
            self.last_unwrapped = 0;
        }
    }

    fn unwrap(&mut self, epoch: u64, wire_seq: u32) -> u64 {
        if epoch < self.epoch {
            return u64::from(wire_seq);
        }
        if epoch > self.epoch {
            self.epoch = epoch;
            self.last_wire_seq = Some(wire_seq);
            self.last_unwrapped = u64::from(wire_seq);
            return self.last_unwrapped;
        }
        match self.last_wire_seq {
            None => {
                self.last_wire_seq = Some(wire_seq);
                self.last_unwrapped = u64::from(wire_seq);
                self.last_unwrapped
            }
            Some(last) => {
                let delta = wire_seq.wrapping_sub(last) as i32;
                if delta > 0 {
                    let next = self.last_unwrapped.wrapping_add(delta as u64);
                    self.last_wire_seq = Some(wire_seq);
                    self.last_unwrapped = next;
                    next
                } else if delta == 0 {
                    self.last_unwrapped
                } else {
                    let back = (delta as i64).unsigned_abs();
                    self.last_unwrapped.wrapping_sub(back)
                }
            }
        }
    }
}

/// Rolling 1-second audio bitrate tracker + bridge feeding [`ViewerAudioEvent`]s
/// into [`AdaptiveJitterBuffer`] and [`PlaybackStatus`].
#[derive(Default)]
pub struct AudioTelemetryBridge {
    received_bytes: VecDeque<(Instant, usize)>,
    seq_unwrapper: AudioSeqUnwrapper,
}

impl AudioTelemetryBridge {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_expired(&mut self, now: Instant) {
        while self
            .received_bytes
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(1))
        {
            self.received_bytes.pop_front();
        }
    }

    pub(crate) fn record_payload_bytes_at(&mut self, now: Instant, bytes: usize) {
        self.prune_expired(now);
        self.received_bytes.push_back((now, bytes));
    }

    pub fn bitrate_kbps(&mut self, now: Instant) -> u32 {
        self.prune_expired(now);
        let bytes: usize = self.received_bytes.iter().map(|(_, n)| *n).sum();
        ((bytes * 8) / 1000) as u32
    }

    /// Feeds a received [`ViewerAudioEvent`] into `jitter` and updates `status`
    /// metrics without touching video state.
    pub fn ingest_event(
        &mut self,
        event: &ViewerAudioEvent,
        jitter: &mut AdaptiveJitterBuffer,
        arrival_us: u64,
        status: Option<&PlaybackStatus>,
        decode_opus: impl FnMut(&[u8]) -> Option<Vec<f32>>,
    ) {
        self.ingest_pcm(event, jitter, arrival_us, status, decode_opus);
    }

    pub(super) fn ingest_pcm<T: AsRef<[f32]>>(
        &mut self,
        event: &ViewerAudioEvent,
        jitter: &mut AdaptiveJitterBuffer,
        arrival_us: u64,
        status: Option<&PlaybackStatus>,
        decode_opus: impl FnOnce(&[u8]) -> Option<T>,
    ) {
        match event {
            ViewerAudioEvent::EpochReset { audio_epoch, .. } => {
                self.seq_unwrapper.reset_epoch(*audio_epoch);
                jitter.begin_epoch(*audio_epoch);
                if let Some(status) = status {
                    status.record_audio_reset();
                    let stats = jitter.stats();
                    let kbps = self.bitrate_kbps(Instant::now());
                    status.update_audio_metrics(
                        kbps,
                        stats.jitter_ms.round().max(0.0) as u32,
                        stats.underrun_count,
                    );
                }
            }
            ViewerAudioEvent::StateChanged { state, host_muted } => {
                if let Some(status) = status {
                    status.set_audio_state(*state, *host_muted);
                }
            }
            ViewerAudioEvent::Frame { audio_epoch, frame } => {
                let now = Instant::now();
                if frame.is_silence_heartbeat() {
                    let unwrapped_seq = self.seq_unwrapper.unwrap(*audio_epoch, frame.seq);
                    jitter.push_silent_heartbeat_in_epoch(
                        *audio_epoch,
                        unwrapped_seq,
                        AUDIO_FRAME_SAMPLES_PER_CH,
                        arrival_us,
                    );
                } else {
                    self.record_payload_bytes_at(now, frame.payload.len());
                    if let Some(pcm) = decode_opus(&frame.payload) {
                        let unwrapped_seq = self.seq_unwrapper.unwrap(*audio_epoch, frame.seq);
                        jitter.push_audio_in_epoch(
                            *audio_epoch,
                            unwrapped_seq,
                            pcm.as_ref(),
                            arrival_us,
                        );
                    }
                }
                if let Some(status) = status {
                    let stats = jitter.stats();
                    let kbps = self.bitrate_kbps(now);
                    status.update_audio_metrics(
                        kbps,
                        stats.jitter_ms.round().max(0.0) as u32,
                        stats.underrun_count,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_stream_wire::{AUDIO_FLAG_SILENCE_HEARTBEAT, MAX_AUDIO_FRAME_BYTES};

    fn render_frame(audio_epoch: u64, seq: u32) -> ViewerAudioEvent {
        ViewerAudioEvent::Frame {
            audio_epoch,
            frame: AudioFrame::opus(seq, u64::from(seq) * 20_000, vec![1]),
        }
    }

    #[test]
    fn render_handoff_preserves_reset_state_and_frame_arrivals_under_load() {
        let mut handoff = AudioRenderHandoff::new(1);
        let start = Instant::now();
        let at = |us| start + Duration::from_micros(us);
        let reset = ViewerAudioEvent::EpochReset {
            audio_epoch: 2,
            reason: Some(AudioResetReason::SendBacklog),
        };
        handoff.push(render_frame(1, 0), at(0));
        handoff.push(reset.clone(), at(1));
        for i in 0..80 {
            handoff.push(
                ViewerAudioEvent::StateChanged {
                    state: AudioHostState::ProcessLoopback,
                    host_muted: i % 2 == 1,
                },
                at(2 + i),
            );
        }
        let capacity = AudioRenderHandoff::FRAME_CAPACITY as u32;
        for seq in 0..capacity + 3 {
            handoff.push(render_frame(2, seq), at(100 + u64::from(seq)));
        }
        handoff.push(render_frame(1, 1), at(200));

        let mut batch = Vec::new();
        handoff.drain_into(&mut batch);
        assert_eq!(batch.len(), capacity as usize + 2);
        assert_eq!(batch[0], (reset, at(1)));
        assert_eq!(
            batch[1],
            (
                ViewerAudioEvent::StateChanged {
                    state: AudioHostState::ProcessLoopback,
                    host_muted: true,
                },
                at(81),
            )
        );
        for (item, seq) in batch[2..].iter().zip(3..capacity + 3) {
            let mut expected = render_frame(2, seq);
            if seq == 3
                && let ViewerAudioEvent::Frame { frame, .. } = &mut expected
            {
                frame.flags |= AUDIO_FLAG_DISCONTINUITY;
            }
            assert_eq!(*item, (expected, at(100 + u64::from(seq))));
        }
        assert!(handoff.is_empty());
    }

    #[test]
    fn render_handoff_folds_resets_and_retires_intermediate_frames() {
        let mut handoff = AudioRenderHandoff::new(1);
        let at = Instant::now();
        let reset = |audio_epoch| ViewerAudioEvent::EpochReset {
            audio_epoch,
            reason: None,
        };
        let state = ViewerAudioEvent::StateChanged {
            state: AudioHostState::EndpointLoopbackNoMute,
            host_muted: false,
        };
        handoff.push(reset(2), at);
        handoff.push(render_frame(2, 0), at);
        handoff.push(state.clone(), at);
        handoff.push(reset(3), at);
        handoff.push(render_frame(3, 0), at);
        handoff.push(reset(2), at);

        let mut batch = Vec::new();
        handoff.drain_into(&mut batch);
        assert_eq!(
            batch,
            [(reset(3), at), (state, at), (render_frame(3, 0), at)]
        );
        handoff.push(render_frame(2, 1), at);
        assert!(handoff.is_empty());
    }

    #[test]
    fn production_audio_frame_header_codec_validates_all_bounds() {
        let opus = AudioFrame {
            seq: 42,
            timestamp_us: 840_000,
            flags: AUDIO_FLAG_DISCONTINUITY,
            payload: vec![0xAB; 160],
        };
        let encoded = opus.encode_header().expect("encode opus header");
        assert_eq!(
            AudioFrame::decode_header(&encoded).expect("decode opus header"),
            (42, 840_000, AUDIO_FLAG_DISCONTINUITY, 160)
        );

        let silence = AudioFrame::silence_heartbeat(43, 860_000);
        let encoded = silence.encode_header().expect("encode silence header");
        assert_eq!(
            AudioFrame::decode_header(&encoded).expect("decode silence header"),
            (43, 860_000, AUDIO_FLAG_SILENCE_HEARTBEAT, 0)
        );

        // Oversized non-silence frame (> 4096 B) rejected by production decode_header.
        let mut bad = encoded;
        bad[..2].copy_from_slice(&((MAX_AUDIO_FRAME_BYTES as u16) + 1).to_be_bytes());
        bad[14] = 0;
        assert_eq!(
            AudioFrame::decode_header(&bad).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Non-empty silence heartbeat rejected.
        let mut bad_silence = encoded;
        bad_silence[..2].copy_from_slice(&1u16.to_be_bytes());
        bad_silence[14] = AUDIO_FLAG_SILENCE_HEARTBEAT;
        assert_eq!(
            AudioFrame::decode_header(&bad_silence).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Unknown flag bit rejected.
        let mut bad_flag = encoded;
        bad_flag[14] = 0x80;
        assert_eq!(
            AudioFrame::decode_header(&bad_flag).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn audio_frame_queue_drops_oldest_and_signals_backlog_when_full() {
        let queue = AudioFrameQueue::default();
        let signal = BacklogSignal::default();
        let mut rxs = Vec::new();
        for seq in 0..AUDIO_QUEUE_CAPACITY {
            let (tx, rx) = oneshot::channel();
            assert!(
                queue
                    .push(
                        QueuedAudioFrame {
                            frame: AudioFrame::opus(seq as u32, seq as u64 * 20_000, vec![1; 32]),
                            enqueued_at: Instant::now(),
                            reply: Some(tx),
                        },
                        &signal,
                    )
                    .is_none()
            );
            rxs.push(rx);
        }
        assert!(!signal.take());

        let (tx, _rx) = oneshot::channel();
        let evicted = queue.push(
            QueuedAudioFrame {
                frame: AudioFrame::opus(99, 99 * 20_000, vec![2; 32]),
                enqueued_at: Instant::now(),
                reply: Some(tx),
            },
            &signal,
        );
        assert_eq!(evicted.expect("oldest evicted").frame.seq, 0);
        assert!(signal.take());

        let drained = queue.drain_with(AudioSendOutcome::ResetBacklog { new_epoch: 2 });
        assert_eq!(drained, AUDIO_QUEUE_CAPACITY as u64);
    }

    #[test]
    fn audio_telemetry_bridge_prunes_rolling_window_on_insert_without_publish() {
        let mut bridge = AudioTelemetryBridge::new();
        let start = Instant::now();
        // Simulate 10 seconds of 50 fps audio frames (500 packets) without EVER calling
        // `bitrate_kbps` or passing `status: Some(...)`.
        for step in 0..500u64 {
            let at = start + Duration::from_millis(step * 20);
            bridge.record_payload_bytes_at(at, 320);
            assert!(
                bridge.received_bytes.len() <= 50,
                "rolling 1-second window must stay bounded (<= 50 entries @ 20 ms), got {}",
                bridge.received_bytes.len()
            );
        }
        // Final window holds exactly the trailing 1 second (50 frames * 320 bytes = 128 kbps).
        assert_eq!(bridge.received_bytes.len(), 50);
        let final_at = start + Duration::from_millis(499 * 20);
        assert_eq!(bridge.bitrate_kbps(final_at), 128);
    }

    #[test]
    fn restarted_source_remains_admissible_without_an_intermediate_pause() {
        let mut source = super::super::AudioSourceSequence::default();
        assert!(source.activate(1));
        let mut jitter = AdaptiveJitterBuffer::new();
        jitter.begin_epoch(1);
        let mut bridge = AudioTelemetryBridge::new();
        let mut ingest = |frame: AudioFrame, at| {
            bridge.ingest_event(
                &ViewerAudioEvent::Frame {
                    audio_epoch: 1,
                    frame,
                },
                &mut jitter,
                at,
                None,
                |_| Some(vec![0.1; AUDIO_FRAME_SAMPLES_PER_CH * 2]),
            );
        };
        let packet = |seq| AudioFrame::opus(seq, 0, vec![1]);
        for seq in 0..=1000 {
            let frame = source.admit(1, packet(seq)).unwrap();
            if seq == 1000 {
                ingest(frame, 20_000);
            }
        }
        assert!(source.activate(2));
        assert!(source.admit(1, packet(1001)).is_none());
        let next = source.admit(2, packet(0)).unwrap();
        assert_eq!(next.seq, 1001);
        assert!(next.is_discontinuity());
        ingest(next, 40_000);
        assert_eq!(
            jitter.buffered_samples_per_ch(),
            AUDIO_FRAME_SAMPLES_PER_CH * 2
        );
    }

    #[test]
    fn demux_audio_control_respects_viewer_enable_intent_and_unpauses_on_resume() {
        let slot = LatestAudioSlot::new();
        assert!(!slot.state.lock().unwrap().paused);

        // 1. Delayed DisabledByViewer arriving AFTER viewer already re-enabled
        //    audio must NOT re-pause the admission slot.
        apply_demux_audio_control(
            &slot,
            AudioControlEvent::State {
                state: AudioHostState::DisabledByViewer,
                host_muted: false,
            },
            true,
        );
        assert!(!slot.state.lock().unwrap().paused);

        // 2. DisabledByViewer while viewer actually has audio disabled DOES pause.
        apply_demux_audio_control(
            &slot,
            AudioControlEvent::State {
                state: AudioHostState::DisabledByViewer,
                host_muted: false,
            },
            false,
        );
        assert!(slot.state.lock().unwrap().paused);

        // 3. Delayed ProcessLoopback while viewer has audio disabled must NOT unpause.
        apply_demux_audio_control(
            &slot,
            AudioControlEvent::State {
                state: AudioHostState::ProcessLoopback,
                host_muted: true,
            },
            false,
        );
        assert!(slot.state.lock().unwrap().paused);

        // 4. AudioReset(ViewerResumed) when viewer has audio enabled updates min_epoch
        //    and unpauses the admission slot immediately (even before receiver polls).
        apply_demux_audio_control(
            &slot,
            AudioControlEvent::Reset {
                audio_epoch: 5,
                reason: AudioResetReason::ViewerResumed,
            },
            true,
        );
        {
            let guard = slot.state.lock().unwrap();
            assert!(!guard.paused);
            assert_eq!(guard.min_accept_epoch, 5);
        }

        // 5. Re-pause then verify active AudioState also unpauses when viewer enabled.
        let _ = slot.set_paused(true);
        assert!(slot.state.lock().unwrap().paused);
        apply_demux_audio_control(
            &slot,
            AudioControlEvent::State {
                state: AudioHostState::EndpointLoopbackNoMute,
                host_muted: false,
            },
            true,
        );
        assert!(!slot.state.lock().unwrap().paused);
    }

    #[test]
    fn audio_telemetry_bridge_unwraps_u32_wire_seq_across_wraparound() {
        let mut bridge = AudioTelemetryBridge::new();
        let mut jitter = AdaptiveJitterBuffer::new();
        let pcm = vec![0.25f32; AUDIO_FRAME_SAMPLES_PER_CH * 2];

        for (step, seq) in [u32::MAX - 1, u32::MAX, 0, 1].into_iter().enumerate() {
            let ev = ViewerAudioEvent::Frame {
                audio_epoch: 1,
                frame: AudioFrame::opus(seq, step as u64 * 20_000, vec![0xAA; 80]),
            };
            bridge.ingest_event(&ev, &mut jitter, step as u64 * 20_000, None, |_| {
                Some(pcm.clone())
            });
        }
        assert_eq!(jitter.stats().dropped_stale_seq_count, 0);
        assert_eq!(
            jitter.buffered_samples_per_ch(),
            4 * AUDIO_FRAME_SAMPLES_PER_CH
        );

        // Stale pre-wrap seq (u32::MAX) after wrapping to 1 must still be rejected.
        let stale = ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: AudioFrame::opus(u32::MAX, 100_000, vec![0xBB; 80]),
        };
        bridge.ingest_event(&stale, &mut jitter, 100_000, None, |_| Some(pcm.clone()));
        assert_eq!(jitter.stats().dropped_stale_seq_count, 1);

        // EpochReset restarts sequence tracking cleanly for epoch 2.
        bridge.ingest_event(
            &ViewerAudioEvent::EpochReset {
                audio_epoch: 2,
                reason: Some(AudioResetReason::SendBacklog),
            },
            &mut jitter,
            120_000,
            None,
            |_| None,
        );
        let epoch2_frame = ViewerAudioEvent::Frame {
            audio_epoch: 2,
            frame: AudioFrame::opus(0, 140_000, vec![0xCC; 80]),
        };
        bridge.ingest_event(&epoch2_frame, &mut jitter, 140_000, None, |_| {
            Some(pcm.clone())
        });
        assert_eq!(jitter.stats().dropped_stale_seq_count, 1);
        assert_eq!(jitter.buffered_samples_per_ch(), AUDIO_FRAME_SAMPLES_PER_CH);
    }
}

#[cfg(test)]
mod control_mailbox_tests {
    use super::*;

    #[tokio::test]
    async fn control_mailbox_coalesces_unpolled_updates_without_losing_retirement() {
        let mailbox = AudioControlMailbox::default();
        for audio_epoch in 2..4096 {
            mailbox.push(AudioControlEvent::Reset {
                audio_epoch,
                reason: AudioResetReason::SendBacklog,
            });
            mailbox.push(AudioControlEvent::State {
                state: AudioHostState::Unavailable,
                host_muted: false,
            });
            mailbox.push(AudioControlEvent::State {
                state: AudioHostState::DisabledByViewer,
                host_muted: false,
            });
            mailbox.push(AudioControlEvent::State {
                state: AudioHostState::ProcessLoopback,
                host_muted: true,
            });
        }
        mailbox.push(AudioControlEvent::Reset {
            audio_epoch: 2,
            reason: AudioResetReason::ViewerResumed,
        });
        assert_eq!(mailbox.pending.lock().unwrap().len(), 4);
        assert!(matches!(
            mailbox.recv().await,
            AudioControlEvent::Reset {
                audio_epoch: 4095,
                ..
            }
        ));
        assert!(matches!(
            mailbox.recv().await,
            AudioControlEvent::State {
                state: AudioHostState::Unavailable,
                ..
            }
        ));
        assert!(matches!(
            mailbox.recv().await,
            AudioControlEvent::State {
                state: AudioHostState::DisabledByViewer,
                ..
            }
        ));
        assert_eq!(
            mailbox.recv().await,
            AudioControlEvent::State {
                state: AudioHostState::ProcessLoopback,
                host_muted: true
            }
        );
    }
}

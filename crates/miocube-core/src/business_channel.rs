//! Application IO and reliable byte progress retained across member streams.
use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
};

#[cfg(feature = "nat-lab-test-hooks")]
use tokio::sync::watch;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Notify,
};
use tokio_util::bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio_util::sync::CancellationToken;

use crate::{
    channel_stream::{ChannelStream, END_CHANNEL, RECOVERY_EXPIRED, REPLACE_CARRIER},
    data_stream::CHUNK_BYTES,
    forwarding::{ChannelRequest, TcpMode},
    transport_flow::{self, FlowEnd, classify_error},
};

pub type ChannelFailure = Box<dyn std::error::Error + Send + Sync>;

/// Carrier lifetime and recoverable termination are supplied by each host adapter.
pub trait ChannelTransport {
    fn session_end(&self) -> Option<FlowEnd> {
        None
    }

    fn network_interrupted(&self) -> bool {
        matches!(
            self.session_end(),
            Some(FlowEnd::Lost | FlowEnd::Superseded)
        )
    }

    fn application_stop(&self, _code: u64) -> bool {
        false
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum ChannelClass {
    Forwarding,
    File,
    Terminal,
    Throughput,
    Notifications,
}
impl ChannelClass {
    fn terminal_bytes(self, count: usize) -> usize {
        if self == Self::Terminal { count } else { 0 }
    }

    fn file_bytes(self, count: usize) -> usize {
        if self == Self::File { count } else { 0 }
    }

    fn throughput_bytes(self, count: usize) -> usize {
        if self == Self::Throughput { count } else { 0 }
    }

    fn notifications_bytes(self, count: usize) -> usize {
        if self == Self::Notifications {
            count
        } else {
            0
        }
    }

    fn upload_batch_bytes(self) -> usize {
        match self {
            Self::File | Self::Throughput => 4 * CHUNK_BYTES,
            Self::Forwarding | Self::Terminal => CHUNK_BYTES,
            Self::Notifications => crate::notifications::MAX_WIRE_FRAME_BYTES + 4,
        }
    }

    fn receive_handoff_bytes(self) -> usize {
        match self {
            Self::File => 4 * CHUNK_BYTES,
            Self::Throughput => 8 * CHUNK_BYTES,
            Self::Forwarding | Self::Terminal => CHUNK_BYTES,
            Self::Notifications => crate::notifications::MAX_WIRE_FRAME_BYTES + 4,
        }
    }
}

/// Accounting only: channels do not borrow capacity from a node-wide pool.
#[derive(Default)]
struct Usage {
    send: usize,
    receive: usize,
    terminal_send: usize,
    file_send: usize,
    throughput_send: usize,
    notifications_send: usize,
    terminal_receive: usize,
    file_receive: usize,
    throughput_receive: usize,
    notifications_receive: usize,
    peak_send: usize,
    peak_receive: usize,
}
pub struct ChannelContext {
    pub policy: crate::forwarding::ChannelPolicy,
    usage: Mutex<Usage>,
    #[cfg(feature = "nat-lab-test-hooks")]
    changed: watch::Sender<u64>,
}
impl ChannelContext {
    pub fn new(policy: crate::forwarding::ChannelPolicy) -> io::Result<Arc<Self>> {
        policy.validate()?;
        Ok(Arc::new(Self {
            policy,
            usage: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            changed: watch::channel(0).0,
        }))
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn notify(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn status(&self) -> serde_json::Value {
        let usage = self.usage.lock().unwrap();
        serde_json::json!({
            "send_bytes": usage.send,
            "receive_bytes": usage.receive,
            "terminal_send_bytes": usage.terminal_send,
            "terminal_receive_bytes": usage.terminal_receive,
            "forwarding_send_bytes": usage.send - usage.terminal_send - usage.file_send - usage.throughput_send - usage.notifications_send,
            "forwarding_receive_bytes": usage.receive - usage.terminal_receive - usage.file_receive - usage.throughput_receive - usage.notifications_receive,
            "file_send_bytes": usage.file_send,
            "file_receive_bytes": usage.file_receive,
            "throughput_send_bytes": usage.throughput_send,
            "notifications_send_bytes": usage.notifications_send,
            "throughput_receive_bytes": usage.throughput_receive,
            "notifications_receive_bytes": usage.notifications_receive,
            "peak_send_bytes": usage.peak_send,
            "peak_receive_bytes": usage.peak_receive,
            "policy": self.policy
        })
    }
}

#[derive(Debug)]
pub struct RecoveryExpired;
impl std::fmt::Display for RecoveryExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("business_channel_recovery_expired")
    }
}
impl std::error::Error for RecoveryExpired {}

#[cfg(feature = "nat-lab-test-hooks")]
#[derive(Default)]
pub struct TestHooks {
    pub paused: std::sync::atomic::AtomicBool,
    pub suppressed: std::sync::atomic::AtomicU64,
    pub delivery_limit: std::sync::atomic::AtomicU64,
    pub write_waits: std::sync::atomic::AtomicU64,
    pub reconciliation_paused: std::sync::atomic::AtomicBool,
    pub reconciliation_snapshots: std::sync::atomic::AtomicU64,
    pub recovery_windows: std::sync::atomic::AtomicU64,
}
impl ChannelRequest {
    pub(crate) fn new(origin: crate::forwarding::ChannelOrigin) -> Self {
        Self {
            origin,
            id: hex::encode(rand::random::<[u8; 16]>()),
            resume: false,
            generation: 0,
        }
    }

    pub fn next_attempt(&self) -> io::Result<Self> {
        Ok(Self {
            resume: true,
            generation: self.generation.checked_add(1).ok_or_else(invalid)?,
            ..self.clone()
        })
    }
}

#[derive(Debug)]
pub struct OpenOutcomeUnknown;
impl std::fmt::Display for OpenOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("open_outcome_unknown")
    }
}
impl std::error::Error for OpenOutcomeUnknown {}

pub fn first_open_failure(error: ChannelFailure) -> ChannelFailure {
    if error.is::<RecoveryExpired>() {
        OpenOutcomeUnknown.into()
    } else {
        error
    }
}

fn open_failure(opening: bool, error: ChannelFailure) -> ChannelFailure {
    if opening {
        first_open_failure(error)
    } else if error.is::<OpenOutcomeUnknown>() {
        "original business channel ended".into()
    } else {
        error
    }
}

#[derive(Debug)]
pub struct OpenBusy;
impl std::fmt::Display for OpenBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("peer_busy_not_opened")
    }
}
impl std::error::Error for OpenBusy {}

#[derive(Debug)]
pub struct OpenReceiptLost(pub io::Error);
impl std::fmt::Display for OpenReceiptLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "business channel ready receipt lost: {}", self.0)
    }
}
impl std::error::Error for OpenReceiptLost {}

fn retryable_io(error: &io::Error, end: &FlowEnd) -> bool {
    if *end == FlowEnd::AdmissionDenied
        || *end == FlowEnd::PeerStop(u64::from(END_CHANNEL))
        || *end == FlowEnd::PeerStop(u64::from(RECOVERY_EXPIRED))
    {
        return false;
    }
    !matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::Unsupported
    )
}

pub(crate) fn opening_io(error: io::Error) -> ChannelFailure {
    let end = classify_error(&error);
    if end == FlowEnd::PeerStop(u64::from(RECOVERY_EXPIRED)) {
        RecoveryExpired.into()
    } else if retryable_io(&error, &end) {
        OpenReceiptLost(error).into()
    } else {
        error.into()
    }
}

pub fn retryable(error: &ChannelFailure) -> bool {
    error.is::<n0_future::time::Elapsed>()
        || error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| retryable_io(e, &classify_error(e)))
}

async fn within_recovery<T>(
    deadline: n0_future::time::Instant,
    work: impl Future<Output = Result<T, ChannelFailure>>,
) -> Result<T, ChannelFailure> {
    if n0_future::time::Instant::now() >= deadline {
        return Err(RecoveryExpired.into());
    }
    // Let a timed open fence its own streams with RECOVERY_EXPIRED.
    tokio::select! {
        biased;
        result = work => result,
        _ = n0_future::time::sleep_until(deadline) => Err(RecoveryExpired.into()),
    }
}

#[derive(Debug)]
pub enum ChannelError {
    NetworkInterrupted,
    RecoveryExpired,
    Business(io::Error),
}

impl ChannelError {
    fn stop_code(&self) -> u32 {
        match self {
            Self::NetworkInterrupted => REPLACE_CARRIER,
            Self::RecoveryExpired => RECOVERY_EXPIRED,
            Self::Business(_) => END_CHANNEL,
        }
    }
}

pub fn carrier_error(transport: &impl ChannelTransport, error: io::Error) -> ChannelError {
    let end = classify_error(&error);
    carrier_outcome(transport, end, Some(error))
}

pub fn carrier_end(transport: &impl ChannelTransport, end: FlowEnd) -> ChannelError {
    carrier_outcome(transport, end, None)
}

fn carrier_outcome(
    transport: &impl ChannelTransport,
    end: FlowEnd,
    error: Option<io::Error>,
) -> ChannelError {
    match end {
        FlowEnd::PeerStop(code) if code == u64::from(RECOVERY_EXPIRED) => {
            return ChannelError::RecoveryExpired;
        }
        FlowEnd::PeerStop(code) => {
            if code != u64::from(END_CHANNEL) && !transport.application_stop(code) {
                return ChannelError::NetworkInterrupted;
            }
        }
        FlowEnd::ClosedStream | FlowEnd::Eof | FlowEnd::Lost | FlowEnd::Superseded => {
            return ChannelError::NetworkInterrupted;
        }
        FlowEnd::AdmissionDenied => {}
        _ if transport.network_interrupted() => return ChannelError::NetworkInterrupted,
        _ => {}
    }
    ChannelError::Business(error.unwrap_or_else(|| io::Error::other(end)))
}

async fn stopped(
    stream: &iroh::endpoint::StreamControl,
    transport: &impl ChannelTransport,
) -> ChannelError {
    match transport_flow::stopped(stream).await {
        FlowEnd::ClosedCleanly => std::future::pending().await,
        end => carrier_end(transport, end),
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid business channel progress",
    )
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Progress {
    accepted: u64,
    delivered: u64,
    fin: bool,
}

impl Progress {
    const LEN: usize = 17;

    fn encode(self) -> [u8; Self::LEN] {
        let mut bytes = [0; Self::LEN];
        bytes[..8].copy_from_slice(&self.accepted.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.delivered.to_be_bytes());
        bytes[16] = u8::from(self.fin);
        bytes
    }

    fn decode(bytes: [u8; Self::LEN]) -> io::Result<Self> {
        if bytes[16] > 1 {
            return Err(invalid());
        }
        Ok(Self {
            accepted: u64::from_be_bytes(bytes[..8].try_into().unwrap()),
            delivered: u64::from_be_bytes(bytes[8..16].try_into().unwrap()),
            fin: bytes[16] == 1,
        })
    }
}

const INITIAL_READ: usize = 4096;

fn next_read_limit(limit: usize, count: usize) -> usize {
    if count == limit {
        (limit * 2).min(CHUNK_BYTES)
    } else if count < limit / 2 {
        INITIAL_READ
    } else {
        limit
    }
}
const UPLOAD_BATCH_CHUNKS: usize = 8;
const DOWNLOAD_BATCH_CHUNKS: usize = 48;
const DELIVER_IOV_MAX: usize = 64;

#[derive(Default)]
struct ByteQueue {
    chunks: VecDeque<Bytes>,
    len: usize,
}

impl ByteQueue {
    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push(&mut self, chunk: Bytes) {
        if !chunk.is_empty() {
            self.len += chunk.len();
            self.chunks.push_back(chunk);
        }
    }

    fn advance(&mut self, mut count: usize) {
        debug_assert!(count <= self.len);
        self.len -= count;
        while count > 0 {
            let front = self
                .chunks
                .front_mut()
                .expect("byte queue length matches chunks");
            if count < front.len() {
                front.advance(count);
                break;
            }
            count -= front.len();
            self.chunks.pop_front();
        }
    }

    fn copy_and_advance(&mut self, dst: &mut [u8]) -> usize {
        let mut copied = 0;
        let max_bytes = dst.len().min(self.len);
        while copied < max_bytes {
            let front = self
                .chunks
                .front_mut()
                .expect("byte queue length matches chunks");
            let take = front.len().min(max_bytes - copied);
            dst[copied..copied + take].copy_from_slice(&front[..take]);
            copied += take;
            self.len -= take;
            if take < front.len() {
                front.advance(take);
                break;
            }
            self.chunks.pop_front();
        }
        copied
    }

    fn take_vec(&mut self, max_bytes: usize) -> Vec<u8> {
        let take = max_bytes.min(self.len);
        let mut out = Vec::with_capacity(take);
        let mut remaining = take;
        while remaining > 0 {
            let front = self
                .chunks
                .front_mut()
                .expect("byte queue length matches chunks");
            let n = front.len().min(remaining);
            out.extend_from_slice(&front[..n]);
            remaining -= n;
            self.len -= n;
            if n < front.len() {
                front.advance(n);
                break;
            }
            self.chunks.pop_front();
        }
        out
    }

    fn clone_from_cursor(&self, cursor: SendCursor, out: &mut [Bytes], max_bytes: usize) -> usize {
        let mut offset = cursor.offset;
        if cursor.chunk == self.chunks.len() || out.is_empty() || max_bytes == 0 {
            return 0;
        }
        let mut count = 0;
        let mut remaining = max_bytes;
        for chunk in self.chunks.range(cursor.chunk..) {
            let take = (chunk.len() - offset).min(remaining);
            out[count] = if offset == 0 && take == chunk.len() {
                chunk.clone()
            } else {
                chunk.slice(offset..offset + take)
            };
            count += 1;
            remaining -= take;
            offset = 0;
            if count == out.len() || remaining == 0 {
                break;
            }
        }
        count
    }
}

trait ChunkSink {
    fn write_many<'a>(
        &'a mut self,
        bufs: &'a mut [Bytes],
    ) -> impl Future<Output = io::Result<usize>> + 'a;
}

impl ChunkSink for iroh::endpoint::SendStream {
    async fn write_many<'a>(&'a mut self, bufs: &'a mut [Bytes]) -> io::Result<usize> {
        let mut slice = bufs;
        self.write_many_chunks(&mut slice).await.map_err(Into::into)
    }
}

#[derive(Clone, Copy, Default)]
struct SendCursor {
    chunk: usize,
    offset: usize,
}

#[derive(Default)]
struct State {
    cursor: SendCursor,
    // Bytes stay here until the peer has accepted them into its channel buffer.
    pending: ByteQueue,
    acknowledged: u64,
    remote_delivered: u64,
    // The active writer permits at most one chunk of read-ahead. Recovery
    // retains existing bytes but never reads new application data.
    uploading: bool,
    upload_generation: u64,
    sent: u64,
    replay_capacity: usize,
    local_fin: bool,
    fin_acknowledged: bool,
    received: ByteQueue,
    progress: Progress,
    progress_wake_at: u64,
    delivered_fin: bool,
    reader_dropped: bool,
    carrier_closed: bool,
    receive_aborted: bool,
    send_aborted: bool,
    recovery_deadline: Option<n0_future::time::Instant>,
}
impl State {
    fn restart_upload(&mut self) {
        self.sent = self.acknowledged;
        self.cursor = SendCursor::default();
    }

    fn wrote(&mut self, count: usize) {
        self.sent += count as u64;
        self.cursor.offset += count;
        while let Some(chunk) = self.pending.chunks.get(self.cursor.chunk) {
            if self.cursor.offset < chunk.len() {
                break;
            }
            self.cursor.offset -= chunk.len();
            self.cursor.chunk += 1;
        }
    }

    fn end(&self) -> u64 {
        self.acknowledged + self.pending.len() as u64
    }
    fn acknowledge(&mut self, progress: Progress) -> io::Result<()> {
        if progress.accepted < self.acknowledged
            || progress.accepted > self.sent
            || progress.delivered < self.remote_delivered
            || progress.delivered > progress.accepted
            || self.fin_acknowledged && !progress.fin
            || progress.fin && (!self.local_fin || progress.accepted != self.end())
        {
            return Err(invalid());
        }
        let before = self.pending.chunks.len();
        self.pending
            .advance((progress.accepted - self.acknowledged) as usize);
        self.cursor.chunk -= before - self.pending.chunks.len();
        if self.cursor.chunk == 0 {
            self.cursor.offset = (self.sent - progress.accepted) as usize;
        }
        self.acknowledged = progress.accepted;
        self.remote_delivered = progress.delivered;
        self.fin_acknowledged |= progress.fin;
        Ok(())
    }
}

#[derive(Default)]
struct Signals {
    read: Notify,
    upload: Notify,
    download: Notify,
    deliver: Notify,
    progress: Notify,
    send_abort: CancellationToken,
}

/// Local IO stays alive while the carrier future waits for another stream.
/// Each carry owns all old stream futures, fencing them before replacement.
pub struct BusinessChannel {
    state: Mutex<State>,
    signals: Signals,
    budget: Arc<ChannelContext>,
    class: ChannelClass,
    response_mode: TcpMode,
    #[cfg(feature = "nat-lab-test-hooks")]
    hooks: Arc<TestHooks>,
}
#[derive(Debug, PartialEq, Eq)]
enum UploadStep {
    AwaitLocalRead,
    Wrote,
    Finish,
    Abort,
}

/// Stops local read-ahead even when an in-flight writer is cancelled.
struct ActiveUpload<'a>(&'a BusinessChannel);
impl Drop for ActiveUpload<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.0.state.lock().unwrap();
            state.uploading = false;
            state.upload_generation = state.upload_generation.wrapping_add(1);
        }
        self.0.signals.read.notify_waiters();
    }
}

impl Drop for BusinessChannel {
    fn drop(&mut self) {
        let state = self.state.lock().unwrap();
        let mut usage = self.budget.usage.lock().unwrap();
        usage.send -= state.pending.len();
        usage.terminal_send -= self.class.terminal_bytes(state.pending.len());
        usage.file_send -= self.class.file_bytes(state.pending.len());
        usage.throughput_send -= self.class.throughput_bytes(state.pending.len());
        usage.notifications_send -= self.class.notifications_bytes(state.pending.len());
        usage.receive -= state.received.len();
        usage.terminal_receive -= self.class.terminal_bytes(state.received.len());
        usage.file_receive -= self.class.file_bytes(state.received.len());
        usage.throughput_receive -= self.class.throughput_bytes(state.received.len());
        usage.notifications_receive -= self.class.notifications_bytes(state.received.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn portable_recovery_limit_also_bounds_lost_ready() {
        use crate::{forwarding::ChannelPolicy, node_backup::PortableTransport};
        use n0_future::time::{Duration, Instant};
        let source = PortableTransport {
            business_channel: ChannelPolicy { recovery_ms: 1500 },
            congestion_control: Some(iroh::endpoint::CongestionControl::Cubic),
        };
        let restored = source.resolve(None, None).unwrap();
        let context = ChannelContext::new(restored.business_channel).unwrap();
        assert_eq!(context.status()["policy"]["recovery_ms"], 1500);
        let channel = BusinessChannel::file_transfer(context);
        let long = Instant::now() + Duration::from_secs(60);
        let limit = channel.opening_deadline(long);
        assert!(limit <= Instant::now() + Duration::from_millis(1500));
        assert_eq!(channel.begin_recovery(), limit);
        let short = Instant::now() + Duration::from_millis(100);
        assert_eq!(channel.opening_deadline(short), short);
        assert_eq!(channel.opening_deadline(long), short);
        assert_eq!(channel.begin_recovery(), short);
    }

    #[tokio::test]
    async fn notification_frame_never_straddles_carrier_admission() {
        let context = ChannelContext::new(Default::default()).unwrap();
        let channel = Arc::new(BusinessChannel::new(context, ChannelClass::Notifications));
        let (mut writer, _reader) = BusinessChannel::direct_io(channel.clone());
        let frame = Bytes::from_static(&[0, 0, 0, 2, b'{', b'}']);
        {
            let mut state = channel.state.lock().unwrap();
            state.uploading = true;
            state.replay_capacity = frame.len() - 1;
        }
        let mut blocked = Box::pin(writer.write_bytes(frame.clone()));
        assert!(futures_util::poll!(blocked.as_mut()).is_pending());
        assert_eq!(channel.unconfirmed_bytes(), 0);
        drop(ActiveUpload(&channel));
        {
            let mut state = channel.state.lock().unwrap();
            state.uploading = true;
            state.replay_capacity = frame.len();
        }
        assert_eq!(
            blocked.await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        writer.write_bytes(frame.clone()).await.unwrap();
        drop(ActiveUpload(&channel));
        assert_eq!(channel.unconfirmed_bytes(), frame.len());
    }

    #[test]
    fn notifications_do_not_borrow_forwarding_counters() {
        let context = ChannelContext::new(Default::default()).unwrap();
        let class = ChannelClass::Notifications;
        assert_eq!(class.upload_batch_bytes(), 8196);
        assert_eq!(class.receive_handoff_bytes(), 8196);
        let channel = BusinessChannel::new(context.clone(), class);
        channel.test_push_received(Bytes::from_static(b"test"), false);
        assert_eq!(context.status()["notifications_receive_bytes"], 4);
        assert_eq!(context.status()["forwarding_receive_bytes"], 0);
        drop(channel);
        assert_eq!(context.status()["notifications_receive_bytes"], 0);
    }

    #[test]
    fn upload_grows_on_full_reads_and_releases_burst_capacity() {
        let mut limit = INITIAL_READ;
        for _ in 0..10 {
            limit = next_read_limit(limit, limit);
        }
        assert_eq!(limit, CHUNK_BYTES);
        assert_eq!(next_read_limit(limit, 1), INITIAL_READ);
    }

    #[test]
    fn delayed_ack_moves_cursor_into_shortened_front() {
        let mut state = State::default();
        for i in 0..1024 {
            state.pending.push(Bytes::from_static(b"abcd"));
            state.wrote(4);
            assert_eq!(state.cursor.chunk, i + 1);
        }
        state.pending.push(Bytes::from_static(b"abcd"));
        state.wrote(2);
        state
            .acknowledge(Progress {
                accepted: 4097,
                ..Default::default()
            })
            .unwrap();
        let mut out = [Bytes::new()];
        assert_eq!(
            state.pending.clone_from_cursor(state.cursor, &mut out, 4),
            1
        );
        assert_eq!(&out[0][..], b"cd");
        state.restart_upload();
        assert_eq!(
            state.pending.clone_from_cursor(state.cursor, &mut out, 4),
            1
        );
        assert_eq!(&out[0][..], b"bcd");
    }

    struct NoopTransport;
    impl ChannelTransport for NoopTransport {}

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn control_only_stop_replaces_the_pair_on_the_same_session() {
        use crate::{
            channel_stream::MemberPair,
            member_service::{MemberService, tests::pair_with_receive_window},
        };

        let (client, server, local, remote) = pair_with_receive_window(None).await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let service = MemberService::FileChannel;
            let (pair, request) = MemberPair::open(&local, service, None).await.unwrap();
            let first = remote.accept_bi().await.unwrap();
            let second = remote.accept_bi().await.unwrap();
            let (data, mut control) = if first.is_business_control() {
                (second, first)
            } else {
                (first, second)
            };
            assert!(data.is_business() && control.is_business_control());
            control.streams().1.stop(REPLACE_CARRIER.into()).unwrap();
            let end = transport_flow::observe_end(
                &local,
                &pair.data.control(),
                Some(&pair.control.control()),
            )
            .await;
            assert_eq!(end, FlowEnd::PeerStop(u64::from(REPLACE_CARRIER)));
            assert_eq!(transport_flow::peer_stop(&pair.data.control(), None), None);
            assert!(matches!(
                carrier_end(&NoopTransport, end),
                ChannelError::NetworkInterrupted
            ));
            assert_eq!(transport_flow::member_end(&local), None);

            let (mut next, retry) = MemberPair::open(&local, service, Some(&request))
                .await
                .unwrap();
            assert!(retry.resume);
            assert_eq!(retry.id, request.id);
            assert_eq!(retry.generation, request.generation + 1);
            let mut first = remote.accept_bi().await.unwrap();
            let mut second = remote.accept_bi().await.unwrap();
            let control = if first.is_business_control() {
                &mut first
            } else {
                &mut second
            };
            control.streams().0.finish().unwrap();
            let channel = BusinessChannel::new(
                ChannelContext::new(Default::default()).unwrap(),
                ChannelClass::File,
            );
            assert!(matches!(
                channel
                    .receive_progress(next.control.streams().1, &NoopTransport)
                    .await,
                Err(ChannelError::NetworkInterrupted)
            ));
            assert!(!channel.state.lock().unwrap().progress.fin);
            assert_eq!(transport_flow::member_end(&local), None);
        })
        .await
        .unwrap();
        tokio::join!(client.close(), server.close());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn provider_retries_interrupted_ready_only_within_the_original_window() {
        use crate::member_service::{MemberService, tests::pair_with_receive_window};
        use std::{cell::Cell, time::Duration};

        #[derive(Debug)]
        struct Replaced(FlowEnd);
        impl ChannelTransport for Replaced {
            fn session_end(&self) -> Option<FlowEnd> {
                Some(FlowEnd::Superseded)
            }
        }

        let (client, server, local, _remote) = pair_with_receive_window(None).await;
        let service = MemberService::FileChannel;
        let (_, first, mut request) = ChannelStream::open_member(&local, service, None)
            .await
            .unwrap();
        let (send, replacements) = tokio::sync::mpsc::channel(4);
        for end in [
            FlowEnd::Superseded,
            FlowEnd::Lost,
            FlowEnd::ClosedStream,
            FlowEnd::Eof,
        ] {
            let (_, stream, retry) = ChannelStream::open_member(&local, service, Some(&request))
                .await
                .unwrap();
            request = retry;
            send.try_send((end, stream)).unwrap();
        }

        let mut policy = crate::forwarding::ChannelPolicy::default();
        assert_eq!(policy.recovery_ms, 60_000);
        policy.recovery_ms = 1_000;
        let channel = BusinessChannel::file_transfer(ChannelContext::new(policy).unwrap());
        let bound = Cell::new(0);
        let provider = channel.serve_provider(
            (Replaced(FlowEnd::LocallyClosed), first),
            replacements,
            "slot closed",
            |end| {
                bound.set(bound.get() + 1);
                Ok(Replaced(end))
            },
            async |carrier: &Replaced| {
                if carrier.0 == FlowEnd::Superseded {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
                Err(carrier_end(carrier, carrier.0.clone()))
            },
        );
        // A fresh second window would last at least 1.6 s. Keep the slot open
        // so the only way out after the fourth failed replacement is expiry.
        let started = tokio::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_millis(1_350), provider)
            .await
            .expect("repeated interruptions extended the original window")
            .unwrap_err();
        assert!(error.is::<RecoveryExpired>());
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(bound.get(), 4);
        drop(send);
        tokio::join!(client.close(), server.close());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn provider_stops_on_denial_local_close_or_revoked_binding_before_ready() {
        use crate::member_service::{MemberService, tests::pair_with_receive_window};

        #[derive(Debug)]
        struct Carrier(Option<FlowEnd>);
        impl ChannelTransport for Carrier {
            fn session_end(&self) -> Option<FlowEnd> {
                self.0.clone()
            }
        }

        let (client, server, local, _remote) = pair_with_receive_window(None).await;
        for (session, end) in [
            (None, FlowEnd::LocallyClosed),
            (Some(FlowEnd::Superseded), FlowEnd::AdmissionDenied),
            (None, FlowEnd::Lost),
        ] {
            let service = MemberService::FileChannel;
            let (_, first, request) = ChannelStream::open_member(&local, service, None)
                .await
                .unwrap();
            let (_, retry, next) = ChannelStream::open_member(&local, service, Some(&request))
                .await
                .unwrap();
            let (mut slot, replacements) = first.open_slot(&request).unwrap();
            slot.reserve(&next, None).unwrap().send(((), retry));
            let channel =
                BusinessChannel::file_transfer(ChannelContext::new(Default::default()).unwrap());
            let provider = channel.serve_provider_with_ready(
                (Carrier(session), first),
                replacements,
                "slot closed",
                |()| Err(io::Error::from(io::ErrorKind::PermissionDenied).into()),
                async |carrier| Err(carrier_end(carrier, end.clone())),
                || panic!("handoff ran before Ready"),
            );
            let error = tokio::time::timeout(std::time::Duration::from_secs(1), provider)
                .await
                .expect("denial must not wait out recovery")
                .unwrap_err()
                .downcast::<io::Error>()
                .unwrap();
            if end == FlowEnd::Lost {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            } else {
                assert_eq!(classify_error(error.as_ref()), end);
            }
        }
        tokio::join!(client.close(), server.close());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn terminal_handoff_stays_pending_until_the_provider_sends_ready() {
        use crate::{
            channel_stream::Pairings,
            forwarding::ChannelReady,
            member_service::{MemberService, tests::pair_with_receive_window},
        };
        use std::{cell::Cell, time::Duration};
        use tokio::{sync::Notify, time::timeout};

        let (client, server, local, remote) = pair_with_receive_window(None).await;
        timeout(Duration::from_secs(3), async {
            let service = MemberService::TerminalChannel;
            let (_, mut client_stream, _) = ChannelStream::open_member(&local, service, None)
                .await
                .unwrap();
            let pairs = Pairings::new(&remote);
            #[cfg(feature = "nat-lab-test-hooks")]
            let fault = crate::channel_stream::PairingFault::default();
            let accept = async || {
                let incoming = remote.incoming_bi().await.unwrap();
                let (offered, stream) = MemberService::accept(incoming, Duration::from_secs(2))
                    .await
                    .unwrap();
                assert_eq!(offered, service);
                stream
            };
            let first = accept().await;
            let second = accept().await;
            let bind = async |stream| {
                pairs
                    .match_stream(
                        service,
                        stream,
                        #[cfg(feature = "nat-lab-test-hooks")]
                        &fault,
                    )
                    .await
                    .unwrap()
            };
            let (first, second) = tokio::join!(bind(first), bind(second));
            let (_, stream) = first.xor(second).unwrap();
            let channel = BusinessChannel::new(
                ChannelContext::new(Default::default()).unwrap(),
                ChannelClass::Terminal,
            );
            let (_send, replacements) = tokio::sync::mpsc::channel(1);
            let prepared = Notify::new();
            let send_ready = Notify::new();
            let adopted = Cell::new(false);
            let provider = channel.serve_provider_with_ready(
                (NoopTransport, stream),
                replacements,
                "slot closed",
                |()| Ok(NoopTransport),
                async |_| {
                    prepared.notify_one();
                    send_ready.notified().await;
                    Ok(())
                },
                || assert!(!adopted.replace(true)),
            );
            let consumer = async {
                prepared.notified().await;
                assert!(!adopted.get());
                send_ready.notify_one();
                let ready = client_stream
                    .control
                    .read_control::<ChannelReady>()
                    .await
                    .unwrap();
                assert!(matches!(ready, ChannelReady::Connected { attached: true }));
                assert!(adopted.get());
            };
            tokio::select! {
                _ = consumer => {}
                _ = provider => panic!("provider ended while the first carrier was still open"),
            }
        })
        .await
        .unwrap();
        tokio::join!(client.close(), server.close());
    }

    #[test]
    fn opening_distinguishes_denial_expiry_and_lost_receipt() {
        for error in [
            io::Error::other(FlowEnd::AdmissionDenied),
            io::Error::from(io::ErrorKind::PermissionDenied),
            io::Error::other(FlowEnd::PeerStop(u64::from(END_CHANNEL))),
        ] {
            let denied = opening_io(error);
            assert!(!denied.is::<OpenReceiptLost>() && !retryable(&denied));
        }
        let expired = FlowEnd::PeerStop(u64::from(RECOVERY_EXPIRED));
        assert!(opening_io(io::Error::other(expired)).is::<RecoveryExpired>());
        for end in [
            FlowEnd::Eof,
            FlowEnd::Lost,
            FlowEnd::PeerStop((1 << 40) + 1),
        ] {
            assert!(opening_io(io::Error::other(end)).is::<OpenReceiptLost>());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn lost_ready_replays_share_one_deadline_and_stop_at_contact_refusal() {
        use crate::member_service::{MemberService, tests::pair_with_receive_window};

        let (client, server, local, _remote) = pair_with_receive_window(None).await;
        let service = MemberService::FileChannel;
        let (_, stream, first) = ChannelStream::open_member(&local, service, None)
            .await
            .unwrap();
        let channel =
            BusinessChannel::file_transfer(ChannelContext::new(Default::default()).unwrap());
        let mut dials = Vec::new();
        let mut opens = Vec::new();
        let network = channel.carry_with_recovery(
            (NoopTransport, stream, first.clone()),
            |_, request, at| {
                assert_eq!(request.origin, first.origin);
                assert_eq!(request.id, first.id);
                opens.push((request.generation, at));
                std::future::ready(Err(opening_io(io::Error::other(FlowEnd::Lost))))
            },
            |at, previous| {
                dials.push((previous.generation, at));
                let local = &local;
                async move {
                    if previous.resume {
                        return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
                    }
                    let (_, stream, next) =
                        ChannelStream::open_member(local, service, Some(&previous)).await?;
                    Ok((NoopTransport, stream, next))
                }
            },
        );
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), network)
            .await
            .expect("a refused contact must not wait for recovery expiry")
            .unwrap_err();
        assert_eq!(
            error.downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        let deadline = channel.recovery_deadline().unwrap();
        assert_eq!(opens, [(0, None), (1, Some(deadline))]);
        assert_eq!(dials, [(0, deadline), (1, deadline)]);
        tokio::join!(client.close(), server.close());
    }

    #[tokio::test]
    async fn abort_interrupts_a_pending_carrier_write() {
        struct BlockedSink;
        impl ChunkSink for BlockedSink {
            async fn write_many<'a>(&'a mut self, _bufs: &'a mut [Bytes]) -> io::Result<usize> {
                std::future::pending().await
            }
        }
        let channel = Arc::new(BusinessChannel::new(
            ChannelContext::new(Default::default()).unwrap(),
            ChannelClass::Forwarding,
        ));
        channel
            .state
            .lock()
            .unwrap()
            .pending
            .push(Bytes::from_static(b"pending"));
        channel.budget.usage.lock().unwrap().send = 7;
        let (mut writer, _reader) = BusinessChannel::direct_io(channel.clone());
        let mut sink = BlockedSink;
        let mut pending = Box::pin(channel.write_pending(&mut sink));
        assert!(futures_util::poll!(pending.as_mut()).is_pending());
        writer.abort();
        assert_eq!(pending.await.unwrap(), UploadStep::Abort);
        assert_eq!(channel.state.lock().unwrap().sent, 0);
        assert!(channel.signals.send_abort.is_cancelled());
    }

    #[tokio::test]
    async fn recovery_expiry_closes_request_before_draining_response() {
        use tokio::io::AsyncReadExt;
        let channel = BusinessChannel::new(
            ChannelContext::new(Default::default()).unwrap(),
            ChannelClass::Forwarding,
        );
        channel.test_push_received(Bytes::from_static(b"accepted"), false);
        let (mut request, read) = tokio::io::duplex(1);
        let (write, mut response) = tokio::io::duplex(1);
        let mut upload = Box::pin(request.write_all(b"request"));
        assert!(futures_util::poll!(upload.as_mut()).is_pending());
        let mut run = Box::pin(channel.run(read, write, async { Err(RecoveryExpired.into()) }));
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let error = upload.await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        let mut received = Vec::new();
        let (outcome, result) = tokio::join!(run, response.read_to_end(&mut received));
        assert!(outcome.unwrap_err().is::<RecoveryExpired>());
        result.unwrap();
        assert_eq!(received, b"accepted");
    }

    #[tokio::test]
    async fn tcp_exchange_handles_zero_response_and_truncates_extra_bytes() {
        async fn carrier(
            channel: &BusinessChannel,
            response: &'static [u8],
        ) -> Result<(), ChannelFailure> {
            {
                let mut state = channel.state.lock().unwrap();
                state.uploading = true;
                state.replay_capacity = CHUNK_BYTES * 2;
            }
            channel.signals.read.notify_waiters();
            if !response.is_empty() {
                channel.test_push_received(Bytes::from_static(response), false);
            }
            loop {
                let notified = channel.signals.upload.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let finished = {
                    let mut state = channel.state.lock().unwrap();
                    let unsent = (state.end() - state.sent) as usize;
                    state.wrote(unsent);
                    state.local_fin
                };
                channel.signals.read.notify_waiters();
                if finished {
                    break;
                }
                notified.await;
            }
            channel.test_push_received(Bytes::new(), true);
            loop {
                let notified = channel.signals.progress.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if channel.state.lock().unwrap().delivered_fin {
                    break;
                }
                notified.await;
            }
            Ok(())
        }

        for (expected, sent, wanted) in [(0, &b""[..], &b""[..]), (3, &b"abcdef"[..], &b"abc"[..])]
        {
            let channel = BusinessChannel::new(
                ChannelContext::new(Default::default()).unwrap(),
                ChannelClass::Forwarding,
            );
            let received = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                channel.exchange_tcp(b"request", expected, carrier(&channel, sent)),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(received, wanted);
        }
    }

    #[tokio::test]
    async fn upload_borrows_wrapped_tail_across_short_writes_ack_and_replay() {
        struct ShortSink {
            observed: Vec<u8>,
            ranges: Vec<std::ops::Range<usize>>,
            blocked_once: bool,
        }
        impl ChunkSink for ShortSink {
            async fn write_many<'a>(&'a mut self, bufs: &'a mut [Bytes]) -> io::Result<usize> {
                let mut total_offered = 0usize;
                for chunk in bufs.iter() {
                    let start = chunk.as_ptr() as usize;
                    assert!(
                        self.ranges
                            .iter()
                            .any(|range| range.contains(&start) && start + chunk.len() <= range.end),
                        "upload must zero-copy share retained Bytes storage"
                    );
                    total_offered += chunk.len();
                }
                assert!(total_offered <= CHUNK_BYTES);
                if !self.blocked_once {
                    self.blocked_once = true;
                    return std::future::pending().await;
                }
                let mut remaining = total_offered.min(8191);
                let mut written = 0;
                for chunk in bufs.iter() {
                    if remaining == 0 {
                        break;
                    }
                    let take = chunk.len().min(remaining);
                    self.observed.extend_from_slice(&chunk[..take]);
                    written += take;
                    remaining -= take;
                }
                Ok(written)
            }
        }
        let channel = BusinessChannel::new(
            ChannelContext::new(Default::default()).unwrap(),
            ChannelClass::Forwarding,
        );
        let payload: Vec<u8> = (0..(2 * CHUNK_BYTES + 257))
            .map(|n| (n % 251) as u8)
            .collect();
        let ranges = {
            let mut state = channel.state.lock().unwrap();
            for chunk in payload.chunks(4093) {
                state.pending.push(Bytes::copy_from_slice(chunk));
            }
            state.local_fin = true;
            state
                .pending
                .chunks
                .iter()
                .map(|c| c.as_ptr() as usize..c.as_ptr() as usize + c.len())
                .collect::<Vec<_>>()
        };
        channel.budget.usage.lock().unwrap().send = payload.len();
        let mut write = ShortSink {
            observed: Vec::new(),
            ranges,
            blocked_once: false,
        };
        {
            let mut blocked = Box::pin(channel.write_pending(&mut write));
            assert!(futures_util::poll!(blocked.as_mut()).is_pending());
        }
        assert!(write.observed.is_empty());
        // Unsent read-ahead cannot be released while the stream is blocked.
        assert!(
            channel
                .acknowledge(Progress {
                    accepted: 1,
                    ..Progress::default()
                })
                .is_err()
        );
        let mut accepted = 0;
        loop {
            match channel.write_pending(&mut write).await.unwrap() {
                UploadStep::Finish => break,
                UploadStep::Wrote => {}
                UploadStep::AwaitLocalRead => panic!("all bytes are already buffered"),
                UploadStep::Abort => panic!("channel was not aborted"),
            }
            if accepted == 0 && write.observed.len() > payload.len() / 3 {
                accepted = write.observed.len() as u64 / 2;
                assert!(
                    channel
                        .acknowledge(Progress {
                            accepted,
                            ..Progress::default()
                        })
                        .is_ok()
                );
            }
        }
        assert_eq!(write.observed, payload);
        // A replacement carrier starts at the last accepted position.
        write.observed.clear();
        channel.state.lock().unwrap().restart_upload();
        while channel.write_pending(&mut write).await.unwrap() == UploadStep::Wrote {}
        assert_eq!(write.observed, payload[accepted as usize..]);
        assert!(
            channel
                .acknowledge(Progress {
                    accepted: payload.len() as u64,
                    fin: true,
                    ..Progress::default()
                })
                .is_ok()
        );
        assert!(channel.state.lock().unwrap().fin_acknowledged);
    }

    #[tokio::test]
    async fn short_writes_borrow_receive_storage_and_commit_each_prefix() {
        struct ShortWriter {
            observed: Vec<u8>,
            ranges: Vec<std::ops::Range<usize>>,
            pending: bool,
            polls: usize,
            vectored_polls: usize,
            vectored: bool,
        }
        impl AsyncWrite for ShortWriter {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                assert!(
                    self.ranges.iter().any(|range| {
                        range.contains(&(bytes.as_ptr() as usize))
                            && bytes.as_ptr() as usize + bytes.len() <= range.end
                    }),
                    "delivery must borrow retained receive storage"
                );
                self.polls += 1;
                self.pending = !self.pending;
                if self.pending {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                let count = bytes.len().min(31);
                self.observed.extend_from_slice(&bytes[..count]);
                Poll::Ready(Ok(count))
            }
            fn poll_write_vectored(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                bufs: &[io::IoSlice<'_>],
            ) -> Poll<io::Result<usize>> {
                assert!(bufs.len() <= DELIVER_IOV_MAX);
                for slice in bufs {
                    let bytes = slice.as_ref();
                    assert!(
                        self.ranges.iter().any(|range| {
                            range.contains(&(bytes.as_ptr() as usize))
                                && bytes.as_ptr() as usize + bytes.len() <= range.end
                        }),
                        "vectored delivery must borrow retained Bytes chunks"
                    );
                }
                self.polls += 1;
                self.vectored_polls += 1;
                self.pending = !self.pending;
                if self.pending {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                let mut remaining = 2777usize;
                let mut written = 0;
                for slice in bufs {
                    if remaining == 0 {
                        break;
                    }
                    let take = slice.len().min(remaining);
                    self.observed.extend_from_slice(&slice[..take]);
                    written += take;
                    remaining -= take;
                }
                Poll::Ready(Ok(written))
            }
            fn is_write_vectored(&self) -> bool {
                self.vectored
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        let payload: Vec<_> = (0..256 * 1024).map(|n| (n % 251) as u8).collect();
        for vectored in [false, true] {
            let budget = ChannelContext::new(Default::default()).unwrap();
            let channel = BusinessChannel::new(budget, ChannelClass::Forwarding);
            let ranges = {
                let mut state = channel.state.lock().unwrap();
                for chunk in payload.chunks(1360) {
                    state.received.push(Bytes::copy_from_slice(chunk));
                }
                state.progress.accepted = payload.len() as u64;
                state.progress.fin = true;
                state
                    .received
                    .chunks
                    .iter()
                    .map(|c| c.as_ptr() as usize..c.as_ptr() as usize + c.len())
                    .collect::<Vec<_>>()
            };
            {
                let mut usage = channel.budget.usage.lock().unwrap();
                usage.receive = payload.len();
            }
            let mut write = ShortWriter {
                observed: Vec::new(),
                ranges,
                pending: false,
                polls: 0,
                vectored_polls: 0,
                vectored,
            };
            let start = std::time::Instant::now();
            {
                let mut first_delivery = Box::pin(channel.deliver(&mut write, false));
                assert!(futures_util::poll!(first_delivery.as_mut()).is_pending());
                assert_eq!(channel.state.lock().unwrap().progress.delivered, 0);
            }
            channel.deliver(&mut write, false).await.unwrap();
            assert_eq!(write.observed, payload);
            assert_eq!(channel.budget.status()["receive_bytes"], 0);
            assert_eq!(
                channel.state.lock().unwrap().progress.delivered,
                payload.len() as u64
            );
            if vectored {
                assert!(
                    write.vectored_polls > 0,
                    "must exercise poll_write_vectored"
                );
            }
            eprintln!(
                "SHORT_WRITE vectored={} bytes={} polls={} receive_snapshot_copies=0 elapsed_us={}",
                vectored,
                payload.len(),
                write.polls,
                start.elapsed().as_micros()
            );
        }
    }

    #[test]
    fn progress_coalescing_suppresses_delivered_only_and_flushes_on_watermark_fin_or_tail() {
        assert_eq!(progress_watermark(0), CHUNK_BYTES as u64);
        assert_eq!(progress_watermark(512 * 1024), CHUNK_BYTES as u64);
        assert_eq!(progress_watermark(2 * 1024 * 1024), 128 * 1024);
        assert_eq!(progress_watermark(4 * 1024 * 1024), 256 * 1024);
        assert_eq!(progress_watermark(16 * 1024 * 1024), 256 * 1024);

        let sent = Progress {
            accepted: 1000,
            delivered: 0,
            fin: false,
        };
        let watermark = progress_watermark(4 * 1024 * 1024);
        // Delivered-only change must not trigger a Progress frame.
        let delivered_only = Progress {
            accepted: 1000,
            delivered: 1000,
            fin: false,
        };
        assert!(!should_flush_progress(
            delivered_only,
            sent,
            watermark,
            false
        ));
        assert!(!should_flush_progress(
            delivered_only,
            sent,
            watermark,
            true
        ));

        // Sub-watermark accepted bytes wait for the 5ms tail timer.
        let small = Progress {
            accepted: 1064,
            delivered: 0,
            fin: false,
        };
        assert!(!should_flush_progress(small, sent, watermark, false));
        assert!(should_flush_progress(small, sent, watermark, true));

        // Reaching watermark flushes immediately without waiting for the tail timer.
        let at_watermark = Progress {
            accepted: 1000 + watermark,
            delivered: 0,
            fin: false,
        };
        assert!(should_flush_progress(at_watermark, sent, watermark, false));

        // FIN flushes immediately even with zero new accepted bytes.
        let fin_only = Progress {
            accepted: 1000,
            delivered: 1000,
            fin: true,
        };
        assert!(should_flush_progress(fin_only, sent, watermark, false));
    }

    #[tokio::test]
    async fn channel_local_notify_does_not_wake_sibling_channel_on_same_context() {
        let context = ChannelContext::new(Default::default()).unwrap();
        let first = BusinessChannel::new(context.clone(), ChannelClass::Forwarding);
        let second = BusinessChannel::new(context, ChannelClass::Forwarding);

        let mut second_wait = Box::pin(second.signals.read.notified());
        second_wait.as_mut().enable();
        let mut first_wait = Box::pin(first.signals.read.notified());
        first_wait.as_mut().enable();

        first.signals.read.notify_waiters();
        assert!(futures_util::poll!(first_wait.as_mut()).is_ready());
        assert!(futures_util::poll!(second_wait.as_mut()).is_pending());
    }

    #[tokio::test]
    async fn recovery_expired_drains_buffered_bytes_then_errors_without_forging_fin() {
        let context =
            ChannelContext::new(crate::forwarding::ChannelPolicy { recovery_ms: 20 }).unwrap();
        let sibling = Arc::new(BusinessChannel::file_transfer(context.clone()));
        let (_writer, mut sibling_reader) = BusinessChannel::direct_io(sibling.clone());
        let channel = Arc::new(BusinessChannel::new(context, ChannelClass::File));
        let payload = b"already-accepted-prefix";
        channel.test_push_received(Bytes::from_static(payload), false);
        let deadline = channel.begin_recovery();
        let outcome = channel
            .run_direct(within_recovery(deadline, std::future::pending()))
            .await;
        assert!(outcome.unwrap_err().is::<RecoveryExpired>());
        assert!(n0_future::time::Instant::now() >= deadline);
        assert_eq!(sibling.recovery_deadline(), None);
        assert!(!sibling.signals.send_abort.is_cancelled());
        sibling.test_push_received(Bytes::from_static(b"still live"), true);
        assert_eq!(
            sibling_reader.read_ready(64).await.unwrap().unwrap(),
            b"still live"
        );
        assert_eq!(sibling_reader.read_ready(64).await.unwrap(), None);
        {
            let state = channel.state.lock().unwrap();
            assert!(
                !state.progress.fin,
                "RecoveryExpired must not forge peer FIN"
            );
            assert!(
                state.receive_aborted,
                "RecoveryExpired must mark receive_aborted"
            );
        }
        let mut reader = ChannelReader {
            channel: channel.clone(),
        };
        let drained = reader.read_ready(64).await.unwrap();
        assert_eq!(drained.as_deref(), Some(&payload[..]));
        let err = reader.read_ready(64).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[tokio::test]
    async fn dropping_channel_reader_before_or_after_peer_fin_wakes_report_progress() {
        use tokio::io::AsyncReadExt;

        // Case 1: ChannelReader dropped BEFORE peer FIN arrives (e.g. FileTransfer
        // read `Saved` and returned while peer FIN arrives later).
        let context = ChannelContext::new(Default::default()).unwrap();
        let channel = Arc::new(BusinessChannel::new(context, ChannelClass::File));
        {
            let mut state = channel.state.lock().unwrap();
            state.fin_acknowledged = true;
        }
        let reader = ChannelReader {
            channel: channel.clone(),
        };
        drop(reader);

        let (mut send, mut peer_recv) = tokio::io::duplex(256);
        let report_channel = channel.clone();
        let report = tokio::spawn(async move {
            report_channel
                .report_progress_to(&mut send, &NoopTransport, Progress::default())
                .await
        });

        // Simulate peer FIN arriving with zero extra payload after reader was dropped.
        assert_eq!(channel.accept_downloaded_chunks(&mut []).unwrap(), true);

        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), report)
                .await
                .expect("report_progress must not hang when reader dropped before peer FIN")
                .unwrap()
                .is_ok()
        );
        let mut frame = [0u8; Progress::LEN];
        peer_recv.read_exact(&mut frame).await.unwrap();
        assert!(Progress::decode(frame).unwrap().fin);

        // Case 2: Peer FIN arrived with unread bytes, then ChannelReader is dropped
        // without draining them — must abort receive without forging delivered_fin.
        let context = ChannelContext::new(Default::default()).unwrap();
        let channel = Arc::new(BusinessChannel::new(context, ChannelClass::File));
        let reader = ChannelReader {
            channel: channel.clone(),
        };
        {
            let mut usage = channel.budget.usage.lock().unwrap();
            usage.receive += 4;
            usage.file_receive += 4;
        }
        {
            let mut state = channel.state.lock().unwrap();
            state.fin_acknowledged = true;
            state.progress.accepted = 4;
            state.progress.fin = true;
            state.received.push(Bytes::from_static(b"tail"));
        }
        let (mut send, _peer_recv) = tokio::io::duplex(256);
        let report_channel = channel.clone();
        let report = tokio::spawn(async move {
            report_channel
                .report_progress_to(&mut send, &NoopTransport, Progress::default())
                .await
        });
        drop(reader);
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), report)
            .await
            .expect("report_progress must exit when reader drops with unread tail")
            .unwrap();
        assert!(
            matches!(result, Err(ChannelError::Business(ref err)) if err.kind() == io::ErrorKind::BrokenPipe),
            "unread buffered tail on drop must abort receive instead of forging delivery: {result:?}"
        );
        {
            let state = channel.state.lock().unwrap();
            assert!(!state.delivered_fin);
            assert!(state.receive_aborted);
        }
        assert_eq!(channel.budget.status()["receive_bytes"], 0);

        // Case 3: Reader dropped cleanly with empty queue, then late payload bytes arrive —
        // must NOT advance `progress.accepted` or mark `delivered_fin`.
        let context = ChannelContext::new(Default::default()).unwrap();
        let channel = Arc::new(BusinessChannel::new(context, ChannelClass::File));
        {
            let mut state = channel.state.lock().unwrap();
            state.fin_acknowledged = true;
            state.progress.accepted = 10;
        }
        let reader = ChannelReader {
            channel: channel.clone(),
        };
        drop(reader);
        let mut late = [Bytes::from_static(b"late-tail")];
        let err = channel.accept_downloaded_chunks(&mut late).unwrap_err();
        assert!(
            matches!(err, ChannelError::Business(ref e) if e.kind() == io::ErrorKind::BrokenPipe)
        );
        {
            let state = channel.state.lock().unwrap();
            assert_eq!(
                state.progress.accepted, 10,
                "late bytes after reader drop must not advance accepted"
            );
            assert!(!state.delivered_fin);
            assert!(state.receive_aborted);
        }
        assert_eq!(channel.budget.status()["receive_bytes"], 0);
    }
}

fn progress_watermark(replay_capacity: usize) -> u64 {
    (replay_capacity / 16).clamp(CHUNK_BYTES, 4 * CHUNK_BYTES) as u64
}

fn should_flush_progress(
    current: Progress,
    sent: Progress,
    watermark: u64,
    tail_expired: bool,
) -> bool {
    let unreported = current.accepted.saturating_sub(sent.accepted);
    let fin_changed = current.fin != sent.fin;
    fin_changed || unreported >= watermark || (unreported > 0 && tail_expired)
}

impl BusinessChannel {
    pub fn new(budget: Arc<ChannelContext>, class: ChannelClass) -> Self {
        Self {
            state: Mutex::new(State::default()),
            signals: Signals::default(),
            budget,
            class,
            response_mode: TcpMode::Stream,
            #[cfg(feature = "nat-lab-test-hooks")]
            hooks: Default::default(),
        }
    }
    pub fn file_transfer(budget: Arc<ChannelContext>) -> Self {
        Self::new(budget, ChannelClass::File)
    }

    pub fn tcp_responder(budget: Arc<ChannelContext>, mode: TcpMode) -> Self {
        let mut channel = Self::new(budget, ChannelClass::Forwarding);
        channel.response_mode = mode;
        channel
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn set_test_hooks(&mut self, hooks: Arc<TestHooks>) {
        self.hooks = hooks;
    }

    pub async fn run<R, W, F>(
        &self,
        mut read: R,
        mut write: W,
        network: F,
    ) -> Result<(), ChannelFailure>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
        F: Future<Output = Result<(), ChannelFailure>>,
    {
        let outcome = {
            let local = async {
                tokio::try_join!(self.read_local(&mut read), self.deliver(&mut write, false))?;
                std::future::pending::<io::Result<()>>().await
            };
            tokio::pin!(network, local);
            tokio::select! {
                result = &mut network => result,
                result = &mut local => result.map_err(Into::into),
            }
        };
        if outcome
            .as_ref()
            .is_err_and(|error| error.is::<RecoveryExpired>())
        {
            // Authorized callers keep all accepted bytes. Stop upload and drain
            // the receive queue in order without forging a peer FIN.
            drop(read);
            self.state.lock().unwrap().receive_aborted = true;
            self.deliver(&mut write, true).await?;
        }
        outcome
    }

    /// Create direct local read/write handles backed by this retained channel's
    /// internal queues, without an intermediate `DuplexStream` hop.
    pub fn direct_io(channel: Arc<Self>) -> (ChannelWriter, ChannelReader) {
        (
            ChannelWriter {
                channel: channel.clone(),
                finished: false,
            },
            ChannelReader { channel },
        )
    }

    #[cfg(test)]
    pub(crate) fn test_push_received(&self, bytes: Bytes, fin: bool) {
        let count = bytes.len();
        if count > 0 {
            let mut usage = self.budget.usage.lock().unwrap();
            usage.receive += count;
            usage.terminal_receive += self.class.terminal_bytes(count);
            usage.file_receive += self.class.file_bytes(count);
            usage.throughput_receive += self.class.throughput_bytes(count);
            usage.notifications_receive += self.class.notifications_bytes(count);
            usage.peak_receive = usage.peak_receive.max(usage.receive);
        }
        let mut state = self.state.lock().unwrap();
        if count > 0 {
            state.received.push(bytes);
            state.progress.accepted += count as u64;
        }
        if fin {
            state.progress.fin = true;
        }
        drop(state);
        self.signals.deliver.notify_waiters();
    }

    /// Run only the network carrier future for a channel driven via `direct_io`.
    /// On clean completion, marks receive FIN so the reader drains all accepted
    /// bytes before observing EOF. On `RecoveryExpired` or other failure, keeps
    /// already-accepted bytes drainable and then fails the reader instead of
    /// forging a peer FIN.
    pub async fn run_direct<F>(&self, network: F) -> Result<(), ChannelFailure>
    where
        F: Future<Output = Result<(), ChannelFailure>>,
    {
        struct DirectGuard<'a> {
            channel: &'a BusinessChannel,
            disarmed: bool,
        }
        impl Drop for DirectGuard<'_> {
            fn drop(&mut self) {
                if !self.disarmed {
                    let mut state = self.channel.state.lock().unwrap();
                    state.carrier_closed = true;
                    state.receive_aborted = true;
                    drop(state);
                    self.channel.signals.read.notify_waiters();
                    self.channel.signals.deliver.notify_waiters();
                }
            }
        }
        let mut guard = DirectGuard {
            channel: self,
            disarmed: false,
        };
        let outcome = network.await;
        guard.disarmed = true;
        {
            let mut state = self.state.lock().unwrap();
            state.carrier_closed = true;
            if outcome.is_ok() {
                state.progress.fin = true;
            } else {
                state.receive_aborted = true;
            }
        }
        self.signals.read.notify_waiters();
        self.signals.deliver.notify_waiters();
        outcome
    }

    async fn read_local<R: AsyncRead + Unpin>(&self, read: &mut R) -> io::Result<()> {
        let mut slab = BytesMut::new();
        let mut limit = INITIAL_READ;
        loop {
            let notified = self.signals.read.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let available = {
                let mut state = self.state.lock().unwrap();
                if self.response_mode == TcpMode::Exchange && state.delivered_fin {
                    state.local_fin = true;
                    drop(state);
                    self.signals.upload.notify_waiters();
                    return Ok(());
                }
                if !state.uploading || state.end() != state.sent {
                    0
                } else {
                    // Retain unconfirmed bytes for recovery, bounded by the
                    // existing QUIC send-buffer capacity, not remote consumption.
                    state
                        .replay_capacity
                        .saturating_sub(state.pending.len())
                        .min(CHUNK_BYTES)
                }
            };
            if available == 0 {
                notified.await;
                continue;
            }
            let available = available.min(limit);
            if slab.capacity() < available || slab.capacity() > limit * 2 {
                slab = BytesMut::with_capacity(available);
            }
            let mut limited = (&mut slab).limit(available);
            let count = tokio::select! {
                biased;
                _ = &mut notified => continue,
                result = read.read_buf(&mut limited) => result?,
            };
            limit = next_read_limit(limit, count);
            let chunk = if count > 0 {
                let chunk = slab.split().freeze();
                let mut usage = self.budget.usage.lock().unwrap();
                usage.send += count;
                usage.terminal_send += self.class.terminal_bytes(count);
                usage.file_send += self.class.file_bytes(count);
                usage.throughput_send += self.class.throughput_bytes(count);
                usage.notifications_send += self.class.notifications_bytes(count);
                usage.peak_send = usage.peak_send.max(usage.send);
                Some(chunk)
            } else {
                None
            };
            {
                let mut state = self.state.lock().unwrap();
                match chunk {
                    Some(chunk) => state.pending.push(chunk),
                    None => state.local_fin = true,
                }
            }
            self.signals.upload.notify_waiters();
            if count == 0 {
                return Ok(());
            }
        }
    }

    pub(crate) fn unconfirmed_bytes(&self) -> usize {
        self.state.lock().unwrap().pending.len()
    }

    pub(crate) fn recovery_deadline(&self) -> Option<n0_future::time::Instant> {
        self.state.lock().unwrap().recovery_deadline
    }

    /// All retries after the same interruption share the original window.
    pub fn begin_recovery(&self) -> n0_future::time::Instant {
        self.recovery_limit(None)
    }

    fn recovery_limit(
        &self,
        contact: Option<n0_future::time::Instant>,
    ) -> n0_future::time::Instant {
        let mut state = self.state.lock().unwrap();
        let deadline = state.recovery_deadline.get_or_insert_with(|| {
            #[cfg(feature = "nat-lab-test-hooks")]
            self.hooks
                .recovery_windows
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            n0_future::time::Instant::now() + self.budget.policy.recovery_window()
        });
        if let Some(contact) = contact {
            *deadline = (*deadline).min(contact);
        }
        *deadline
    }

    /// Losing the first Ready starts recovery before an application is
    /// exposed. Its shorter contact budget also applies to reconciliation.
    pub(crate) fn opening_deadline(
        &self,
        contact: n0_future::time::Instant,
    ) -> n0_future::time::Instant {
        self.recovery_limit(Some(contact))
    }

    /// Open and carry one application object. Only a lost Ready or an interrupted
    /// carrier warrants another pair. The contact owner handles transient dial
    /// failures and backoff; a failure it returns is final.
    ///
    /// Replacements advance the wire attempt, not the recovery clock. Only
    /// successful reconciliation in `carry` ends the current interruption.
    pub async fn carry_with_recovery<T: ChannelTransport, Open, F>(
        &self,
        (mut transport, mut stream, mut request): (T, ChannelStream, ChannelRequest),
        mut open: impl FnMut(ChannelStream, ChannelRequest, Option<n0_future::time::Instant>) -> Open,
        mut reconnect: impl FnMut(n0_future::time::Instant, ChannelRequest) -> F,
    ) -> Result<(), ChannelFailure>
    where
        Open: Future<Output = Result<ChannelStream, ChannelFailure>>,
        F: Future<Output = Result<(T, ChannelStream, ChannelRequest), ChannelFailure>>,
    {
        let mut opening = true;
        loop {
            stream.attempt.matches(&request)?;
            let deadline = self.recovery_deadline();
            let handshake = open(stream, request.clone(), deadline);
            let result = match deadline {
                Some(at) => within_recovery(at, handshake).await,
                None => handshake.await,
            };
            let at = match result {
                Ok(pair) => {
                    opening = false;
                    let Err(error) = self.carry(pair, &transport).await else {
                        return Ok(());
                    };
                    self.recovery_after(error)?
                }
                Err(error) => {
                    let lost = error
                        .downcast::<OpenReceiptLost>()
                        .map_err(|error| open_failure(opening, error))?
                        .0;
                    let end = classify_error(&lost);
                    if !retryable_io(&lost, &end)
                        || matches!(end, FlowEnd::PeerStop(code) if transport.application_stop(code))
                    {
                        return Err(lost.into());
                    }
                    self.begin_recovery()
                }
            };
            let (next, pair, attempt) =
                within_recovery(at, async { reconnect(at, request.clone()).await })
                    .await
                    .map_err(|error| open_failure(opening, error))?;
            // Contact setup can consume attempts before returning a pair.
            if attempt.origin != request.origin
                || attempt.id != request.id
                || attempt.generation <= request.generation
            {
                return Err(invalid().into());
            }
            (transport, stream, request) = (next, pair, attempt);
        }
    }

    /// Reopen only this TCP channel, retaining the original target and caller
    /// on either host. A lost first receipt must never create a second target.
    pub async fn carry_tcp<T: ChannelTransport, F>(
        &self,
        target: std::net::SocketAddr,
        mode: TcpMode,
        transport: T,
        stream: ChannelStream,
        request: ChannelRequest,
        reconnect: impl FnMut(n0_future::time::Instant, ChannelRequest) -> F,
    ) -> Result<(), ChannelFailure>
    where
        F: Future<Output = Result<(T, ChannelStream, ChannelRequest), ChannelFailure>>,
    {
        self.carry_with_recovery(
            (transport, stream, request),
            |stream, request, deadline| async move {
                stream.open_tcp(target, mode, &request, deadline).await
            },
            reconnect,
        )
        .await
    }

    /// One public bounded request/response. Keep the write half open while
    /// waiting for the response; another operation may cancel this one then.
    pub async fn exchange_tcp(
        &self,
        payload: &[u8],
        expected: usize,
        network: impl Future<Output = Result<(), ChannelFailure>>,
    ) -> Result<Vec<u8>, ChannelFailure> {
        use tokio::io::AsyncReadExt;
        crate::forwarding::Exchange::Tcp {
            response_bytes: expected,
        }
        .validate(payload)?;
        // The directions have independent lifetimes: stopping local request
        // reads must release a blocked writer while responses are drained.
        let (mut request, read) = tokio::io::duplex(CHUNK_BYTES);
        let (write, mut response_stream) = tokio::io::duplex(CHUNK_BYTES);
        let run = self.run(read, write, network);
        let exchange = async {
            let (response_ready, ready) = tokio::sync::oneshot::channel();
            let read_failed = CancellationToken::new();
            let upload = async {
                tokio::select! {
                    result = request.write_all(payload) => result?,
                    _ = read_failed.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
                }
                ready
                    .await
                    .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
                request.shutdown().await
            };
            let download = async {
                let result = async {
                    let mut response = Vec::with_capacity(expected);
                    let mut bytes = [0; 8192];
                    while response.len() < expected {
                        let remaining = expected - response.len();
                        let count = n0_future::time::timeout(
                            std::time::Duration::from_secs(60),
                            response_stream.read(&mut bytes[..remaining.min(8192)]),
                        )
                        .await
                        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
                        if count == 0 {
                            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                        }
                        response.extend_from_slice(&bytes[..count]);
                    }
                    let _ = response_ready.send(());
                    // Continue draining while upload completes, so neither side
                    // can block the other when both buffers are full.
                    tokio::io::copy(&mut response_stream, &mut tokio::io::sink()).await?;
                    Ok(response)
                }
                .await;
                if result.is_err() {
                    read_failed.cancel();
                }
                result
            };
            let (sent, received) = tokio::join!(upload, download);
            sent?;
            Ok::<_, io::Error>(received?)
        };
        tokio::pin!(run, exchange);
        tokio::select! {
            result = &mut run => {
                if let Err(error) = result {
                    let _ = exchange.await;
                    return Err(error);
                }
                Ok(exchange.await?)
            }
            result = &mut exchange => {
                let response = result?;
                run.await?;
                Ok(response)
            }
        }
    }

    fn recovery_after(
        &self,
        error: ChannelError,
    ) -> Result<n0_future::time::Instant, ChannelFailure> {
        match error {
            ChannelError::NetworkInterrupted => Ok(self.begin_recovery()),
            ChannelError::Business(error) => Err(error.into()),
            ChannelError::RecoveryExpired => Err(RecoveryExpired.into()),
        }
    }

    /// Run an established carrier to completion, or recover its original
    /// attachment within the channel's remaining window after a network cut.
    pub async fn carry_or_reopen<T, Ready, F>(
        &self,
        stream: ChannelStream,
        transport: &T,
        reopen: impl FnOnce(n0_future::time::Instant) -> F,
    ) -> Result<Option<(T, ChannelStream)>, ChannelFailure>
    where
        T: ChannelTransport,
        F: Future<Output = Result<(T, ChannelStream, Ready), ChannelFailure>>,
    {
        let Err(error) = self.carry(stream, transport).await else {
            return Ok(None);
        };
        let (transport, stream, _) = reopen(self.recovery_after(error)?).await?;
        Ok(Some((transport, stream)))
    }

    /// Drive the provider's already-bound first pair and any admitted replacements.
    /// Only a network interruption enters recovery. Bind each successor to the
    /// original owner before Ready; only completed reconciliation clears the clock.
    /// The caller owns cancellation and what happens after the last carrier.
    pub async fn serve_provider<T, C: ChannelTransport>(
        &self,
        first: (C, ChannelStream),
        replacements: tokio::sync::mpsc::Receiver<(T, ChannelStream)>,
        closed: impl Into<ChannelFailure>,
        bind: impl Fn(T) -> Result<C, ChannelFailure>,
        before_ready: impl AsyncFn(&C) -> Result<(), ChannelError>,
    ) -> Result<C, ChannelFailure> {
        self.serve_provider_with_ready(first, replacements, closed, bind, before_ready, || {})
            .await
    }

    /// Like `serve_provider`, but notify the owner once when it first enters
    /// carriage after writing Ready (and reconciling on a replacement). A
    /// failed or cancelled Ready does not run this hook. This is the provider's
    /// handoff point; it does not prove the consumer published a local handle.
    pub async fn serve_provider_with_ready<T, C: ChannelTransport>(
        &self,
        (mut carrier, mut stream): (C, ChannelStream),
        mut replacements: tokio::sync::mpsc::Receiver<(T, ChannelStream)>,
        closed: impl Into<ChannelFailure>,
        bind: impl Fn(T) -> Result<C, ChannelFailure>,
        before_ready: impl AsyncFn(&C) -> Result<(), ChannelError>,
        on_ready: impl FnOnce(),
    ) -> Result<C, ChannelFailure> {
        let mut on_ready = Some(on_ready);
        loop {
            let Err(error) = self
                .accept_carrier_with_ready(stream, &carrier, before_ready(&carrier), || {
                    if let Some(notify) = on_ready.take() {
                        notify();
                    }
                })
                .await
            else {
                return Ok(carrier);
            };
            let deadline = self.recovery_after(error)?;
            let (next, pair) = tokio::select! {
                biased;
                _ = n0_future::time::sleep_until(deadline) => return Err(RecoveryExpired.into()),
                next = replacements.recv() => match next {
                    Some(pair) => pair,
                    None => return Err(closed.into()),
                },
            };
            if n0_future::time::Instant::now() >= deadline {
                return Err(RecoveryExpired.into());
            }
            carrier = bind(next)?;
            stream = pair;
        }
    }

    pub async fn accept_carrier(
        &self,
        stream: ChannelStream,
        transport: &impl ChannelTransport,
        before_ready: impl Future<Output = Result<(), ChannelError>>,
    ) -> Result<(), ChannelError> {
        self.accept_carrier_with_ready(stream, transport, before_ready, || {})
            .await
    }

    async fn accept_carrier_with_ready(
        &self,
        mut stream: ChannelStream,
        transport: &impl ChannelTransport,
        before_ready: impl Future<Output = Result<(), ChannelError>>,
        on_ready: impl FnOnce(),
    ) -> Result<(), ChannelError> {
        let ready = async {
            before_ready.await?;
            stream
                .control
                .write_control(&crate::forwarding::ChannelReady::Connected { attached: true })
                .await
                .map_err(|error| carrier_error(transport, error))
        };
        let result = match self.recovery_deadline() {
            Some(deadline) => n0_future::time::timeout(
                deadline.saturating_duration_since(n0_future::time::Instant::now()),
                ready,
            )
            .await
            .unwrap_or(Err(ChannelError::RecoveryExpired)),
            None => ready.await,
        };
        if let Err(error) = result {
            stream.fence.abort(error.stop_code());
            return Err(error);
        }
        self.carry_ready(stream, transport, on_ready).await
    }

    pub async fn carry(
        &self,
        stream: ChannelStream,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        self.carry_ready(stream, transport, || {}).await
    }

    pub(crate) async fn carry_ready(
        &self,
        stream: ChannelStream,
        transport: &impl ChannelTransport,
        ready: impl FnOnce(),
    ) -> Result<(), ChannelError> {
        let (mut data_send, mut data_recv) = stream.data;
        let (mut control_send, mut control_recv) = stream.control.into_quic_parts();
        let mut fence = stream.fence;
        let result = async {
            let mut last_sent = Progress::default();
            if stream.attempt.resume {
                // Reconciliation belongs to the original recovery window. A
                // peer snapshot alone does not prove that our snapshot reached it.
                let reconcile = async {
                    const APPLIED: u8 = 1;
                    last_sent = self.state.lock().unwrap().progress;
                    control_send
                        .write_all(&last_sent.encode())
                        .await
                        .map_err(|error| carrier_error(transport, error.into()))?;
                    #[cfg(feature = "nat-lab-test-hooks")]
                    {
                        use std::sync::atomic::Ordering::SeqCst;
                        let mut changes = self.budget.changed.subscribe();
                        while self.hooks.reconciliation_paused.load(SeqCst) {
                            let _ = changes.changed().await;
                        }
                    }
                    let mut record = [0; Progress::LEN];
                    control_recv
                        .read_exact(&mut record)
                        .await
                        .map_err(|error| carrier_end(transport, classify_error(&error)))?;
                    self.acknowledge(Progress::decode(record).map_err(ChannelError::Business)?)?;
                    #[cfg(feature = "nat-lab-test-hooks")]
                    self.hooks
                        .reconciliation_snapshots
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    control_send
                        .write_all(&[APPLIED])
                        .await
                        .map_err(|error| carrier_error(transport, error.into()))?;
                    let mut confirmation = [0];
                    control_recv
                        .read_exact(&mut confirmation)
                        .await
                        .map_err(|error| carrier_end(transport, classify_error(&error)))?;
                    if confirmation != [APPLIED] {
                        return Err(ChannelError::Business(invalid()));
                    }
                    Ok(())
                };
                let deadline = self.begin_recovery();
                let remaining = deadline.saturating_duration_since(n0_future::time::Instant::now());
                if remaining.is_zero() {
                    return Err(ChannelError::RecoveryExpired);
                }
                tokio::select! {
                    result = n0_future::time::timeout(remaining, reconcile) =>
                        result.map_err(|_| ChannelError::RecoveryExpired)?,
                    error = stopped(&fence.data, transport) => Err(error),
                    error = stopped(&fence.control, transport) => Err(error),
                }?;
                if n0_future::time::Instant::now() >= deadline {
                    return Err(ChannelError::RecoveryExpired);
                }
                self.state.lock().unwrap().recovery_deadline = None;
            }
            ready();

            tokio::select! {
                result = async {
                    tokio::try_join!(
                        self.upload(&mut data_send, transport),
                        self.download(&mut data_recv, transport),
                        self.report_progress(&mut control_send, transport, last_sent),
                        self.receive_progress(&mut control_recv, transport),
                    )?;
                    Ok(())
                } => result,
                error = stopped(&fence.data, transport) => Err(error),
                error = stopped(&fence.control, transport) => Err(error),
            }
        }
        .await;
        if let Err(error) = &result {
            fence.abort(error.stop_code());
        } else {
            fence.disarm();
        }
        result
    }

    fn acknowledge(&self, progress: Progress) -> Result<(), ChannelError> {
        let (count, fin_acked) = {
            let mut state = self.state.lock().unwrap();
            let before = state.pending.len();
            state
                .acknowledge(progress)
                .map_err(ChannelError::Business)?;
            (before - state.pending.len(), state.fin_acknowledged)
        };
        if count > 0 {
            let mut usage = self.budget.usage.lock().unwrap();
            usage.send -= count;
            usage.terminal_send -= self.class.terminal_bytes(count);
            usage.file_send -= self.class.file_bytes(count);
            usage.throughput_send -= self.class.throughput_bytes(count);
            usage.notifications_send -= self.class.notifications_bytes(count);
            drop(usage);
            self.signals.read.notify_waiters();
        }
        if fin_acked {
            self.signals.progress.notify_waiters();
        }
        Ok(())
    }

    async fn upload(
        &self,
        send: &mut iroh::endpoint::SendStream,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        if self.state.lock().unwrap().fin_acknowledged {
            // Reconciliation proved the peer already took this direction's
            // FIN. Retire only the unused send half; Drop would issue a FIN.
            let _ = send.reset(0u32.into());
            return Ok(());
        }
        {
            let mut state = self.state.lock().unwrap();
            state.restart_upload();
            state.replay_capacity = send
                .control()
                .send_window()
                .try_into()
                .unwrap_or(usize::MAX);
            if self.class == ChannelClass::Notifications {
                let frame = self.class.upload_batch_bytes();
                state.replay_capacity = state.replay_capacity.clamp(frame, frame * 2);
            }
            state.uploading = true;
        }
        let _active = ActiveUpload(self);
        self.signals.read.notify_waiters();
        loop {
            let notified = self.signals.upload.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self
                .write_pending(send)
                .await
                .map_err(|error| carrier_error(transport, error))?
            {
                UploadStep::Wrote => self.signals.read.notify_waiters(),
                UploadStep::AwaitLocalRead => notified.await,
                UploadStep::Finish => {
                    send.finish()
                        .map_err(|error| carrier_error(transport, error.into()))?;
                    return Ok(());
                }
                UploadStep::Abort => {
                    let _ = send.reset(END_CHANNEL.into());
                    return Err(ChannelError::Business(
                        io::ErrorKind::ConnectionAborted.into(),
                    ));
                }
            }
        }
    }

    async fn write_pending<S: ChunkSink>(&self, sink: &mut S) -> io::Result<UploadStep> {
        let mut chunks: [Bytes; UPLOAD_BATCH_CHUNKS] = std::array::from_fn(|_| Bytes::new());
        let count = {
            let state = self.state.lock().unwrap();
            if state.send_aborted {
                return Ok(UploadStep::Abort);
            }
            let offset = (state.sent - state.acknowledged) as usize;
            if offset == state.pending.len() {
                return Ok(if state.local_fin {
                    UploadStep::Finish
                } else {
                    UploadStep::AwaitLocalRead
                });
            }
            // Clone zero-copy Bytes slices before awaiting QUIC write readiness so
            // state.lock() is never held across an await or QUIC connection lock.
            state.pending.clone_from_cursor(
                state.cursor,
                &mut chunks,
                self.class.upload_batch_bytes(),
            )
        };
        let written = tokio::select! {
            biased;
            _ = self.signals.send_abort.cancelled() => return Ok(UploadStep::Abort),
            result = sink.write_many(&mut chunks[..count]) => result?,
        };
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.state.lock().unwrap().wrote(written);
        Ok(UploadStep::Wrote)
    }

    fn accept_downloaded_chunks(&self, chunks: &mut [Bytes]) -> Result<bool, ChannelError> {
        let count: usize = chunks.iter().map(Bytes::len).sum();
        if count > 0 {
            let mut usage = self.budget.usage.lock().unwrap();
            usage.receive += count;
            usage.terminal_receive += self.class.terminal_bytes(count);
            usage.file_receive += self.class.file_bytes(count);
            usage.throughput_receive += self.class.throughput_bytes(count);
            usage.notifications_receive += self.class.notifications_bytes(count);
            usage.peak_receive = usage.peak_receive.max(usage.receive);
        }
        let (discarded, wake_progress, aborted) = {
            let mut state = self.state.lock().unwrap();
            if chunks.is_empty() {
                state.progress.fin = true;
                if state.reader_dropped && !state.receive_aborted && state.received.is_empty() {
                    state.delivered_fin = true;
                }
                (0, true, state.reader_dropped && state.receive_aborted)
            } else if state.reader_dropped {
                // Never advance `progress.accepted` for payload bytes that cannot be
                // delivered to a dropped reader, or the sender could release its
                // replay buffer for undelivered tail bytes.
                state.receive_aborted = true;
                (count, true, true)
            } else {
                for chunk in chunks.iter_mut() {
                    state.received.push(std::mem::take(chunk));
                }
                state.progress.accepted += count as u64;
                (0, state.progress.accepted >= state.progress_wake_at, false)
            }
        };
        if discarded > 0 {
            let mut usage = self.budget.usage.lock().unwrap();
            usage.receive -= discarded;
            usage.terminal_receive -= self.class.terminal_bytes(discarded);
            usage.file_receive -= self.class.file_bytes(discarded);
            usage.throughput_receive -= self.class.throughput_bytes(discarded);
            usage.notifications_receive -= self.class.notifications_bytes(discarded);
        }
        self.signals.deliver.notify_waiters();
        if wake_progress {
            self.signals.progress.notify_waiters();
        }
        if aborted {
            return Err(ChannelError::Business(io::Error::from(
                io::ErrorKind::BrokenPipe,
            )));
        }
        Ok(chunks.is_empty())
    }

    async fn download(
        &self,
        recv: &mut iroh::endpoint::RecvStream,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        let mut chunks: [Bytes; DOWNLOAD_BATCH_CHUNKS] = std::array::from_fn(|_| Bytes::new());
        loop {
            let notified = self.signals.download.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (fin, aborted, available) = {
                let state = self.state.lock().unwrap();
                (
                    state.progress.fin,
                    state.reader_dropped && state.receive_aborted,
                    // Leave the rest in QUIC until the application makes room.
                    // Only this bounded handoff survives a carrier replacement.
                    self.class
                        .receive_handoff_bytes()
                        .saturating_sub(state.received.len()),
                )
            };
            if aborted {
                return Err(ChannelError::Business(io::Error::from(
                    io::ErrorKind::BrokenPipe,
                )));
            }
            if fin {
                return Ok(());
            }
            if available == 0 {
                tokio::select! {
                    biased;
                    _ = &mut notified => continue,
                    Some(end) = transport_flow::received_reset(recv) => return Err(carrier_end(transport, end)),
                }
            }
            let chunk_count = match recv.read_many_chunks_bounded(&mut chunks, available).await {
                Ok(Some(n)) => n,
                Ok(None) => 0,
                Err(error) => return Err(carrier_error(transport, error.into())),
            };
            if self.accept_downloaded_chunks(&mut chunks[..chunk_count])? {
                return Ok(());
            }
        }
    }

    async fn report_progress(
        &self,
        send: &mut iroh::endpoint::SendStream,
        transport: &impl ChannelTransport,
        sent: Progress,
    ) -> Result<(), ChannelError> {
        self.report_progress_to(send, transport, sent).await?;
        send.finish()
            .map_err(|error| carrier_error(transport, error.into()))
    }

    async fn report_progress_to<W: AsyncWrite + Unpin>(
        &self,
        send: &mut W,
        transport: &impl ChannelTransport,
        mut sent: Progress,
    ) -> Result<(), ChannelError> {
        const PROGRESS_TAIL_DELAY: std::time::Duration = std::time::Duration::from_millis(5);
        #[cfg(feature = "nat-lab-test-hooks")]
        let mut hook_updates = self.budget.changed.subscribe();
        let mut tail_deadline: Option<n0_future::time::Instant> = None;
        let mut tail_expired = false;

        loop {
            #[cfg(feature = "nat-lab-test-hooks")]
            hook_updates.borrow_and_update();

            let notified = self.signals.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (current, complete, aborted, watermark) = {
                let mut state = self.state.lock().unwrap();
                let watermark = progress_watermark(state.replay_capacity);
                let unreported = state.progress.accepted.saturating_sub(sent.accepted);
                let fin_changed = state.progress.fin != sent.fin;
                if !fin_changed && unreported < watermark {
                    state.progress_wake_at = if unreported == 0 {
                        sent.accepted.saturating_add(1)
                    } else {
                        sent.accepted.saturating_add(watermark)
                    };
                }
                (
                    state.progress,
                    state.fin_acknowledged && state.delivered_fin,
                    state.reader_dropped && state.receive_aborted,
                    watermark,
                )
            };
            if aborted {
                return Err(ChannelError::Business(io::Error::from(
                    io::ErrorKind::BrokenPipe,
                )));
            }

            let unreported = current.accepted.saturating_sub(sent.accepted);
            let flush_now = should_flush_progress(current, sent, watermark, tail_expired);

            if flush_now {
                #[cfg(feature = "nat-lab-test-hooks")]
                if self.hooks.paused.load(std::sync::atomic::Ordering::SeqCst) {
                    self.hooks
                        .suppressed
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tail_deadline = None;
                    tail_expired = false;
                    {
                        let mut state = self.state.lock().unwrap();
                        state.progress_wake_at = state.progress.accepted.saturating_add(1);
                    }
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = hook_updates.changed() => {}
                    }
                    continue;
                }
                tail_deadline = None;
                tail_expired = false;
                let mut record = current;
                let mut offset = 0;
                poll_fn(|cx| {
                    while offset < Progress::LEN {
                        if offset == 0 {
                            // A write that has not entered QUIC can still
                            // collapse into the latest cumulative progress.
                            record = self.state.lock().unwrap().progress;
                        }
                        let remaining = &record.encode()[offset..];
                        match Pin::new(&mut *send).poll_write(cx, remaining) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                            Poll::Ready(Ok(count)) => offset += count,
                        }
                    }
                    Poll::Ready(Ok(()))
                })
                .await
                .map_err(|error| carrier_error(transport, error.into()))?;
                sent = record;
            } else if unreported > 0 {
                let now = n0_future::time::Instant::now();
                let deadline = *tail_deadline.get_or_insert(now + PROGRESS_TAIL_DELAY);
                let wait = deadline.saturating_duration_since(now);
                #[cfg(feature = "nat-lab-test-hooks")]
                tokio::select! {
                    _ = &mut notified => {}
                    _ = n0_future::time::sleep(wait) => { tail_expired = true; }
                    _ = hook_updates.changed() => {}
                }
                #[cfg(not(feature = "nat-lab-test-hooks"))]
                tokio::select! {
                    _ = &mut notified => {}
                    _ = n0_future::time::sleep(wait) => { tail_expired = true; }
                }
            } else if complete {
                return Ok(());
            } else {
                tail_deadline = None;
                tail_expired = false;
                #[cfg(feature = "nat-lab-test-hooks")]
                tokio::select! {
                    _ = &mut notified => {}
                    _ = hook_updates.changed() => {}
                }
                #[cfg(not(feature = "nat-lab-test-hooks"))]
                notified.await;
            }
        }
    }

    async fn receive_progress(
        &self,
        recv: &mut iroh::endpoint::RecvStream,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        loop {
            let mut record = [0; Progress::LEN];
            let Some(first) = recv
                .read(&mut record)
                .await
                .map_err(|error| carrier_error(transport, error.into()))?
            else {
                let state = self.state.lock().unwrap();
                // The peer is done reporting only once it has accepted our
                // FIN and seen us accept its FIN. One half-close is not enough.
                return if state.fin_acknowledged && state.progress.fin {
                    Ok(())
                } else {
                    Err(ChannelError::NetworkInterrupted)
                };
            };
            recv.read_exact(&mut record[first..])
                .await
                .map_err(|error| carrier_end(transport, classify_error(&error)))?;
            self.acknowledge(Progress::decode(record).map_err(ChannelError::Business)?)?;
        }
    }

    async fn deliver<W: AsyncWrite + Unpin>(
        &self,
        write: &mut W,
        draining: bool,
    ) -> io::Result<()> {
        let state = &self.state;
        #[cfg(feature = "nat-lab-test-hooks")]
        let mut hook_updates = self.budget.changed.subscribe();
        loop {
            #[cfg(feature = "nat-lab-test-hooks")]
            hook_updates.borrow_and_update();

            let notified = self.signals.deliver.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (count, fin, finished) = poll_fn(|cx| {
                let mut state = state.lock().unwrap();
                if state.delivered_fin || state.received.is_empty() {
                    return Poll::Ready(Ok((
                        0,
                        state.progress.fin,
                        state.delivered_fin || (state.receive_aborted && !state.progress.fin),
                    )));
                }
                #[cfg(feature = "nat-lab-test-hooks")]
                let max_bytes = if !draining {
                    let limit = self
                        .hooks
                        .delivery_limit
                        .load(std::sync::atomic::Ordering::SeqCst);
                    if limit > 0 {
                        limit.saturating_sub(state.progress.delivered) as usize
                    } else {
                        usize::MAX
                    }
                } else {
                    usize::MAX
                };
                #[cfg(not(feature = "nat-lab-test-hooks"))]
                let max_bytes = {
                    let _ = draining;
                    usize::MAX
                };
                if max_bytes == 0 {
                    return Poll::Ready(Ok((0, false, false)));
                }
                let mut slices = [io::IoSlice::new(&[]); DELIVER_IOV_MAX];
                let mut slice_count = 0;
                let mut remaining = max_bytes;
                for chunk in &state.received.chunks {
                    if slice_count == DELIVER_IOV_MAX || remaining == 0 {
                        break;
                    }
                    let take = chunk.len().min(remaining);
                    slices[slice_count] = io::IoSlice::new(&chunk[..take]);
                    slice_count += 1;
                    remaining -= take;
                }
                if slice_count == 0 {
                    return Poll::Ready(Ok((0, false, false)));
                }
                // Borrow retained Bytes chunks only during one synchronous vectored
                // write poll. Partial writes advance the front Bytes cursor cleanly.
                let write_poll = if write.is_write_vectored() && slice_count > 1 {
                    Pin::new(&mut *write).poll_write_vectored(cx, &slices[..slice_count])
                } else {
                    Pin::new(&mut *write).poll_write(cx, slices[0].as_ref())
                };
                let count = match write_poll {
                    Poll::Pending => {
                        #[cfg(feature = "nat-lab-test-hooks")]
                        self.hooks
                            .write_waits
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return Poll::Pending;
                    }
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                    Poll::Ready(Ok(count)) => count,
                };
                state.received.advance(count);
                state.progress.delivered += count as u64;
                Poll::Ready(Ok((count, false, false)))
            })
            .await?;
            if finished {
                return Ok(());
            }
            if count > 0 {
                {
                    let mut usage = self.budget.usage.lock().unwrap();
                    usage.receive -= count;
                    usage.terminal_receive -= self.class.terminal_bytes(count);
                    usage.file_receive -= self.class.file_bytes(count);
                    usage.throughput_receive -= self.class.throughput_bytes(count);
                    usage.notifications_receive -= self.class.notifications_bytes(count);
                }
                self.signals.download.notify_waiters();
            } else if fin {
                write.shutdown().await?;
                state.lock().unwrap().delivered_fin = true;
                self.signals.progress.notify_waiters();
                if self.response_mode == TcpMode::Exchange {
                    self.signals.read.notify_waiters();
                }
                return Ok(());
            } else {
                #[cfg(feature = "nat-lab-test-hooks")]
                tokio::select! {
                    _ = &mut notified => {}
                    _ = hook_updates.changed() => {}
                }
                #[cfg(not(feature = "nat-lab-test-hooks"))]
                notified.await;
            }
        }
    }
}

pub struct ChannelWriter {
    channel: Arc<BusinessChannel>,
    finished: bool,
}

impl ChannelWriter {
    /// Notifications transfer one encoded frame atomically. The subscription
    /// owns queued work; once handed off, only the channel replays byte tails.
    /// A blocked frame must not start on a replacement carrier.
    pub async fn write_bytes(&mut self, mut bytes: Bytes) -> io::Result<()> {
        let generation = if self.channel.class == ChannelClass::Notifications {
            let Some((prefix, body)) = bytes.split_first_chunk::<4>() else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            if crate::notifications::frame_length(*prefix) != Ok(body.len()) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Some(self.channel.state.lock().unwrap().upload_generation)
        } else {
            None
        };
        while !bytes.is_empty() {
            let notified = self.channel.signals.read.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let wrote = {
                let mut state = self.channel.state.lock().unwrap();
                if self.finished || state.local_fin || state.send_aborted || state.carrier_closed {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                if generation.is_some_and(|generation| generation != state.upload_generation) {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                if !state.uploading || state.end() != state.sent {
                    0
                } else {
                    let available = state
                        .replay_capacity
                        .saturating_sub(state.pending.len())
                        .min(self.channel.class.upload_batch_bytes());
                    if available > 0 && (generation.is_none() || available >= bytes.len()) {
                        let take = bytes.len().min(available);
                        let piece = bytes.split_to(take);
                        {
                            let mut usage = self.channel.budget.usage.lock().unwrap();
                            usage.send += take;
                            usage.terminal_send += self.channel.class.terminal_bytes(take);
                            usage.file_send += self.channel.class.file_bytes(take);
                            usage.throughput_send += self.channel.class.throughput_bytes(take);
                            usage.notifications_send +=
                                self.channel.class.notifications_bytes(take);
                            usage.peak_send = usage.peak_send.max(usage.send);
                        }
                        state.pending.push(piece);
                        take
                    } else {
                        0
                    }
                }
            };
            if wrote > 0 {
                self.channel.signals.upload.notify_waiters();
            } else {
                notified.await;
            }
        }
        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if !self.finished {
            self.finished = true;
            let mut state = self.channel.state.lock().unwrap();
            if !state.local_fin {
                state.local_fin = true;
                drop(state);
                self.channel.signals.upload.notify_waiters();
            }
        }
        Ok(())
    }

    /// Explicitly abandon the send direction without forging a clean EOF.
    /// Wakes `upload()` so the underlying carrier resets with `END_CHANNEL`
    /// rather than sending a graceful FIN.
    pub fn abort(&mut self) {
        if !self.finished {
            self.finished = true;
            let mut state = self.channel.state.lock().unwrap();
            if !state.local_fin && !state.send_aborted {
                state.send_aborted = true;
                drop(state);
                self.channel.signals.send_abort.cancel();
                self.channel.signals.upload.notify_waiters();
                self.channel.signals.read.notify_waiters();
            }
        }
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        // Dropping without an explicit `finish()` abandons the send side so a
        // cancelled or failed writer never impersonates a graceful EOF.
        self.abort();
    }
}

pub struct ChannelReader {
    channel: Arc<BusinessChannel>,
}

impl ChannelReader {
    fn release_receive_usage(&self, count: usize) {
        let mut usage = self.channel.budget.usage.lock().unwrap();
        usage.receive -= count;
        usage.terminal_receive -= self.channel.class.terminal_bytes(count);
        usage.file_receive -= self.channel.class.file_bytes(count);
        usage.throughput_receive -= self.channel.class.throughput_bytes(count);
        usage.notifications_receive -= self.channel.class.notifications_bytes(count);
    }

    fn allowed_delivery(&self, state: &State) -> usize {
        #[cfg(feature = "nat-lab-test-hooks")]
        {
            if !state.progress.fin && !state.receive_aborted {
                let limit = self
                    .channel
                    .hooks
                    .delivery_limit
                    .load(std::sync::atomic::Ordering::SeqCst);
                if limit > 0 {
                    return limit.saturating_sub(state.progress.delivered) as usize;
                }
            }
        }
        #[cfg(not(feature = "nat-lab-test-hooks"))]
        let _ = state;
        usize::MAX
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        #[cfg(feature = "nat-lab-test-hooks")]
        let mut hook_updates = self.channel.budget.changed.subscribe();
        loop {
            #[cfg(feature = "nat-lab-test-hooks")]
            hook_updates.borrow_and_update();

            let notified = self.channel.signals.deliver.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            enum Step {
                Read(usize),
                Eof(bool),
                Aborted,
                Wait,
            }
            let step = {
                let mut state = self.channel.state.lock().unwrap();
                if !state.received.is_empty() {
                    let limit = buf.len().min(self.allowed_delivery(&state));
                    if limit > 0 {
                        let copied = state.received.copy_and_advance(&mut buf[..limit]);
                        state.progress.delivered += copied as u64;
                        Step::Read(copied)
                    } else {
                        Step::Wait
                    }
                } else if state.progress.fin {
                    let newly_done = !state.delivered_fin;
                    state.delivered_fin = true;
                    Step::Eof(newly_done)
                } else if state.receive_aborted {
                    Step::Aborted
                } else {
                    Step::Wait
                }
            };
            match step {
                Step::Read(count) => {
                    self.release_receive_usage(count);
                    self.channel.signals.download.notify_waiters();
                    return Ok(count);
                }
                Step::Eof(newly_done) => {
                    if newly_done {
                        self.channel.signals.progress.notify_waiters();
                    }
                    return Ok(0);
                }
                Step::Aborted => return Err(io::ErrorKind::ConnectionAborted.into()),
                Step::Wait => {
                    #[cfg(feature = "nat-lab-test-hooks")]
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = hook_updates.changed() => {}
                    }
                    #[cfg(not(feature = "nat-lab-test-hooks"))]
                    notified.await;
                }
            }
        }
    }

    /// Return up to `max_bytes` currently ready in the channel's receive queue
    /// without waiting to fill `max_bytes`. Returns `Ok(None)` on clean EOF.
    pub async fn read_ready(&mut self, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
        if max_bytes == 0 {
            return Ok(Some(Vec::new()));
        }
        #[cfg(feature = "nat-lab-test-hooks")]
        let mut hook_updates = self.channel.budget.changed.subscribe();
        loop {
            #[cfg(feature = "nat-lab-test-hooks")]
            hook_updates.borrow_and_update();

            let notified = self.channel.signals.deliver.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            enum Step {
                Data(Vec<u8>),
                Eof(bool),
                Aborted,
                Wait,
            }
            let step = {
                let mut state = self.channel.state.lock().unwrap();
                if !state.received.is_empty() {
                    let limit = max_bytes.min(self.allowed_delivery(&state));
                    if limit > 0 {
                        let data = state.received.take_vec(limit);
                        state.progress.delivered += data.len() as u64;
                        Step::Data(data)
                    } else {
                        Step::Wait
                    }
                } else if state.progress.fin {
                    let newly_done = !state.delivered_fin;
                    state.delivered_fin = true;
                    Step::Eof(newly_done)
                } else if state.receive_aborted {
                    Step::Aborted
                } else {
                    Step::Wait
                }
            };
            match step {
                Step::Data(data) => {
                    self.release_receive_usage(data.len());
                    self.channel.signals.download.notify_waiters();
                    return Ok(Some(data));
                }
                Step::Eof(newly_done) => {
                    if newly_done {
                        self.channel.signals.progress.notify_waiters();
                    }
                    return Ok(None);
                }
                Step::Aborted => return Err(io::ErrorKind::ConnectionAborted.into()),
                Step::Wait => {
                    #[cfg(feature = "nat-lab-test-hooks")]
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = hook_updates.changed() => {}
                    }
                    #[cfg(not(feature = "nat-lab-test-hooks"))]
                    notified.await;
                }
            }
        }
    }

    /// Zero-copy drain for throughput sinks: discard up to `max_bytes` currently
    /// ready in the receive queue and return the exact byte count discarded (`0` on EOF).
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn discard_ready(&mut self, max_bytes: usize) -> io::Result<usize> {
        if max_bytes == 0 {
            return Ok(0);
        }
        loop {
            let notified = self.channel.signals.deliver.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            enum Step {
                Drained(usize),
                Eof(bool),
                Aborted,
                Wait,
            }
            let step = {
                let mut state = self.channel.state.lock().unwrap();
                if !state.received.is_empty() {
                    let take = max_bytes.min(state.received.len());
                    state.received.advance(take);
                    state.progress.delivered += take as u64;
                    Step::Drained(take)
                } else if state.progress.fin {
                    let newly_done = !state.delivered_fin;
                    state.delivered_fin = true;
                    Step::Eof(newly_done)
                } else if state.receive_aborted {
                    Step::Aborted
                } else {
                    Step::Wait
                }
            };
            match step {
                Step::Drained(count) => {
                    self.release_receive_usage(count);
                    self.channel.signals.download.notify_waiters();
                    return Ok(count);
                }
                Step::Eof(newly_done) => {
                    if newly_done {
                        self.channel.signals.progress.notify_waiters();
                    }
                    return Ok(0);
                }
                Step::Aborted => return Err(io::ErrorKind::ConnectionAborted.into()),
                Step::Wait => notified.await,
            }
        }
    }
}

impl Drop for ChannelReader {
    fn drop(&mut self) {
        let (discarded, wake_progress) = {
            let mut state = self.channel.state.lock().unwrap();
            state.reader_dropped = true;
            let discarded = state.received.len();
            if discarded > 0 {
                // Unread buffered bytes can never be delivered once the reader is gone.
                // Abort receive instead of forging clean delivery/EOF.
                state.received.advance(discarded);
                state.receive_aborted = true;
                (discarded, true)
            } else if state.progress.fin && !state.delivered_fin && !state.receive_aborted {
                state.delivered_fin = true;
                (0, true)
            } else {
                (0, false)
            }
        };
        if discarded > 0 {
            self.release_receive_usage(discarded);
            self.channel.signals.download.notify_waiters();
        }
        if wake_progress {
            self.channel.signals.progress.notify_waiters();
        }
    }
}

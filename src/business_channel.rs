//! Application IO and reliable byte progress retained across member streams.
use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::watch,
};

use crate::{
    channel_stream::{ChannelStream, END_CHANNEL, RECOVERY_EXPIRED, REPLACE_CARRIER},
    data_stream::CHUNK_BYTES,
    forwarding::{ChannelRequest, TcpMode},
};

pub(crate) type ChannelFailure = Box<dyn std::error::Error + Send + Sync>;

/// Carrier lifetime and recoverable termination are supplied by each host adapter.
pub(crate) trait ChannelTransport {
    fn network_interrupted(&self) -> bool;

    fn application_stop(&self, _code: u64) -> bool {
        false
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ChannelClass {
    Forwarding,
    File,
    Terminal,
}
impl ChannelClass {
    fn terminal_bytes(self, count: usize) -> usize {
        if self == Self::Terminal { count } else { 0 }
    }

    fn file_bytes(self, count: usize) -> usize {
        if self == Self::File { count } else { 0 }
    }
}

/// Accounting only: channels do not borrow capacity from a node-wide pool.
#[derive(Default)]
struct Usage {
    send: usize,
    receive: usize,
    terminal_send: usize,
    file_send: usize,
    terminal_receive: usize,
    file_receive: usize,
    peak_send: usize,
    peak_receive: usize,
}
pub(crate) struct ChannelContext {
    pub policy: crate::forwarding::ChannelPolicy,
    usage: Mutex<Usage>,
    changed: watch::Sender<u64>,
}
impl ChannelContext {
    pub(crate) fn new(policy: crate::forwarding::ChannelPolicy) -> io::Result<Arc<Self>> {
        policy.validate()?;
        let (changed, _) = watch::channel(0);
        Ok(Arc::new(Self { policy, usage: Default::default(), changed }))
    }

    pub(crate) fn notify(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(crate) fn status(&self) -> serde_json::Value {
        let usage = self.usage.lock().unwrap();
        serde_json::json!({
            "send_bytes": usage.send,
            "receive_bytes": usage.receive,
            "terminal_send_bytes": usage.terminal_send,
            "terminal_receive_bytes": usage.terminal_receive,
            "forwarding_send_bytes": usage.send - usage.terminal_send - usage.file_send,
            "forwarding_receive_bytes": usage.receive - usage.terminal_receive - usage.file_receive,
            "file_send_bytes": usage.file_send,
            "file_receive_bytes": usage.file_receive,
            "peak_send_bytes": usage.peak_send,
            "peak_receive_bytes": usage.peak_receive,
            "policy": self.policy
        })
    }
}

#[derive(Debug)]
pub(crate) struct RecoveryExpired;
impl std::fmt::Display for RecoveryExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("business_channel_recovery_expired")
    }
}
impl std::error::Error for RecoveryExpired {}

#[cfg(feature = "nat-lab-test-hooks")]
#[derive(Default)]
pub(crate) struct TestHooks {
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

    pub(crate) fn next_attempt(&self) -> io::Result<Self> {
        Ok(Self {
            resume: true,
            generation: self.generation.checked_add(1).ok_or_else(invalid)?,
            ..self.clone()
        })
    }
}

#[derive(Debug)]
pub(crate) struct OpenOutcomeUnknown;
impl std::fmt::Display for OpenOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("open_outcome_unknown")
    }
}
impl std::error::Error for OpenOutcomeUnknown {}

pub(crate) fn first_open_failure(error: ChannelFailure) -> ChannelFailure {
    if error.is::<RecoveryExpired>() { OpenOutcomeUnknown.into() } else { error }
}

#[derive(Debug)]
pub(crate) struct OpenBusy;
impl std::fmt::Display for OpenBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("peer_busy_not_opened")
    }
}
impl std::error::Error for OpenBusy {}

#[derive(Debug)]
pub(crate) struct OpenReceiptLost(pub io::Error);
impl std::fmt::Display for OpenReceiptLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "business channel ready receipt lost: {}", self.0)
    }
}
impl std::error::Error for OpenReceiptLost {}

pub(crate) fn opening_io(error: io::Error) -> ChannelFailure {
    let stop = peer_stop(&error).map(iroh::endpoint::VarInt::into_inner);
    if stop == Some(u64::from(RECOVERY_EXPIRED)) {
        return RecoveryExpired.into();
    }
    if stop == Some(u64::from(END_CHANNEL)) || matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
        )
    {
        error.into()
    } else {
        OpenReceiptLost(error).into()
    }
}

pub(crate) fn retryable(error: &ChannelFailure) -> bool {
    error.is::<n0_future::time::Elapsed>()
        || error.downcast_ref::<io::Error>().is_some_and(|e| {
            !matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::InvalidInput
                    | io::ErrorKind::Unsupported
            )
        })
}

pub(crate) enum ChannelError {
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

pub(crate) fn peer_stop(error: &io::Error) -> Option<iroh::endpoint::VarInt> {
    use iroh::endpoint::{ReadError, WriteError};

    let cause = error.get_ref()?;
    if let Some(ReadError::Reset(code)) = cause.downcast_ref::<ReadError>() {
        return Some(*code);
    }
    if let Some(WriteError::Stopped(code)) = cause.downcast_ref::<WriteError>() {
        return Some(*code);
    }
    None
}

pub(crate) fn carrier_error(transport: &impl ChannelTransport, error: io::Error) -> ChannelError {
    use iroh::endpoint::{ReadError, WriteError};

    if let Some(code) = peer_stop(&error) {
        return match u32::try_from(code.into_inner()) {
            Ok(END_CHANNEL) => ChannelError::Business(error),
            Ok(RECOVERY_EXPIRED) => ChannelError::RecoveryExpired,
            Ok(code) if transport.application_stop(u64::from(code)) => ChannelError::Business(error),
            _ => ChannelError::NetworkInterrupted,
        };
    }
    let local_stream_closed = error.get_ref().is_some_and(|cause| {
        matches!(cause.downcast_ref::<ReadError>(), Some(ReadError::ClosedStream))
            || matches!(cause.downcast_ref::<WriteError>(), Some(WriteError::ClosedStream))
            || cause.is::<iroh::endpoint::ClosedStream>()
    });
    if local_stream_closed || error.kind() == io::ErrorKind::UnexpectedEof || transport.network_interrupted() {
        ChannelError::NetworkInterrupted
    } else {
        ChannelError::Business(error)
    }
}

async fn stopped(
    stream: &iroh::endpoint::StreamControl,
    transport: &impl ChannelTransport,
) -> ChannelError {
    use iroh::endpoint::WriteError;

    match stream.stopped().await {
        Ok(Some(code)) => carrier_error(transport, WriteError::Stopped(code).into()),
        Ok(None) => std::future::pending().await,
        Err(error) => carrier_error(transport, WriteError::from(error).into()),
    }
}

fn read_exact_error(error: iroh::endpoint::ReadExactError) -> io::Error {
    use iroh::endpoint::ReadExactError;

    match error {
        ReadExactError::ReadError(error) => error.into(),
        ReadExactError::FinishedEarly(_) => io::Error::new(io::ErrorKind::UnexpectedEof, error),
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

#[derive(Default)]
struct State {
    // Bytes stay here until the peer has accepted them into its channel buffer.
    pending: VecDeque<u8>,
    acknowledged: u64,
    remote_delivered: u64,
    // The active writer permits at most one chunk of read-ahead. Recovery
    // retains existing bytes but never reads new application data.
    uploading: bool,
    sent: u64,
    replay_capacity: usize,
    local_fin: bool,
    fin_acknowledged: bool,
    received: VecDeque<u8>,
    progress: Progress,
    delivered_fin: bool,
    recovery_deadline: Option<n0_future::time::Instant>,
}
impl State {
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
        self.pending
            .drain(..(progress.accepted - self.acknowledged) as usize);
        self.acknowledged = progress.accepted;
        self.remote_delivered = progress.delivered;
        self.fin_acknowledged |= progress.fin;
        Ok(())
    }
}

/// Local IO stays alive while the carrier future waits for another stream.
/// Each carry owns all old stream futures, fencing them before replacement.
pub(crate) struct BusinessChannel {
    state: Mutex<State>,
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
}

/// Stops local read-ahead even when an in-flight writer is cancelled.
struct ActiveUpload<'a>(&'a BusinessChannel);
impl Drop for ActiveUpload<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().uploading = false;
        self.0.budget.notify();
    }
}

impl Drop for BusinessChannel {
    fn drop(&mut self) {
        let state = self.state.lock().unwrap();
        let mut usage = self.budget.usage.lock().unwrap();
        usage.send -= state.pending.len();
        usage.terminal_send -= self.class.terminal_bytes(state.pending.len());
        usage.file_send -= self.class.file_bytes(state.pending.len());
        usage.receive -= state.received.len();
        usage.terminal_receive -= self.class.terminal_bytes(state.received.len());
        usage.file_receive -= self.class.file_bytes(state.received.len());
        drop(usage);
        self.budget.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upload_borrows_wrapped_tail_across_short_writes_ack_and_replay() {
        struct ShortWriter {
            observed: Vec<u8>,
            ranges: [std::ops::Range<usize>; 2],
            blocked_once: bool,
        }
        impl AsyncWrite for ShortWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                let start = bytes.as_ptr() as usize;
                assert!(self.ranges.iter().any(|range| {
                    range.contains(&start) && start + bytes.len() <= range.end
                }), "upload must borrow retained send storage");
                assert!(bytes.len() <= CHUNK_BYTES);
                if !self.blocked_once {
                    self.blocked_once = true;
                    return Poll::Pending;
                }
                let count = bytes.len().min(8191);
                self.observed.extend_from_slice(&bytes[..count]);
                Poll::Ready(Ok(count))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        let channel = BusinessChannel::new(ChannelContext::new(Default::default()).unwrap(), ChannelClass::Forwarding);
        let payload = {
            let mut state = channel.state.lock().unwrap();
            state.pending = VecDeque::with_capacity(2 * CHUNK_BYTES + 257);
            let capacity = state.pending.capacity();
            state.pending.extend((0..capacity).map(|n| (n % 251) as u8));
            state.pending.rotate_left(123);
            state.local_fin = true;
            assert!(!state.pending.as_slices().1.is_empty());
            state.pending.iter().copied().collect::<Vec<_>>()
        };
        channel.budget.usage.lock().unwrap().send = payload.len();
        let ranges = || {
            let state = channel.state.lock().unwrap();
            let (front, back) = state.pending.as_slices();
            [front.as_ptr() as usize..front.as_ptr() as usize + front.len(),
             back.as_ptr() as usize..back.as_ptr() as usize + back.len()]
        };
        let mut write = ShortWriter { observed: Vec::new(), ranges: ranges(), blocked_once: false };
        {
            let mut blocked = Box::pin(channel.write_pending(&mut write));
            assert!(futures_util::poll!(blocked.as_mut()).is_pending());
        }
        assert!(write.observed.is_empty());
        // Unsent read-ahead cannot be released while the stream is blocked.
        assert!(channel.acknowledge(Progress { accepted: 1, ..Progress::default() }).is_err());
        let mut accepted = 0;
        loop {
            write.ranges = ranges();
            match channel.write_pending(&mut write).await.unwrap() {
                UploadStep::Finish => break,
                UploadStep::Wrote => {}
                UploadStep::AwaitLocalRead => panic!("all bytes are already buffered"),
            }
            if accepted == 0 && write.observed.len() > payload.len() / 3 {
                accepted = write.observed.len() as u64 / 2;
                assert!(channel.acknowledge(Progress { accepted, ..Progress::default() }).is_ok());
            }
        }
        assert_eq!(write.observed, payload);
        // A replacement carrier starts at the last accepted position.
        write.observed.clear();
        channel.state.lock().unwrap().sent = accepted;
        while channel.write_pending(&mut write).await.unwrap() == UploadStep::Wrote {}
        assert_eq!(write.observed, payload[accepted as usize..]);
        assert!(channel.acknowledge(Progress {
            accepted: payload.len() as u64, fin: true, ..Progress::default()
        }).is_ok());
        assert!(channel.state.lock().unwrap().fin_acknowledged);
    }

    #[tokio::test]
    async fn short_writes_borrow_receive_storage_and_commit_each_prefix() {
        struct ShortWriter {
            observed: Vec<u8>,
            range: std::ops::Range<usize>,
            pending: bool,
            polls: usize,
        }
        impl AsyncWrite for ShortWriter {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                assert!(
                    self.range.contains(&(bytes.as_ptr() as usize)),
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
        let budget = ChannelContext::new(Default::default()).unwrap();
        let channel = BusinessChannel::new(budget, ChannelClass::Forwarding);
        let mut payload: Vec<_> = (0..256 * 1024).map(|n| (n % 251) as u8).collect();
        let range = {
            let mut state = channel.state.lock().unwrap();
            state.received = VecDeque::from(payload.clone());
            state.received.rotate_left(123);
            state.progress.accepted = payload.len() as u64;
            state.progress.fin = true;
            let (front, back) = state.received.as_slices();
            assert!(!back.is_empty(), "exercise both deque segments");
            back.as_ptr() as usize..front.as_ptr() as usize + front.len()
        };
        payload.rotate_left(123);
        {
            let mut usage = channel.budget.usage.lock().unwrap();
            usage.receive = payload.len();
        }
        let mut write = ShortWriter {
            observed: Vec::new(),
            range,
            pending: false,
            polls: 0,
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
        eprintln!(
            "SHORT_WRITE bytes={} polls={} receive_snapshot_copies=0 elapsed_us={}",
            payload.len(),
            write.polls,
            start.elapsed().as_micros()
        );
    }

}

impl BusinessChannel {
    pub(crate) fn new(budget: Arc<ChannelContext>, class: ChannelClass) -> Self {
        Self {
            state: Mutex::new(State::default()),
            budget,
            class,
            response_mode: TcpMode::Stream,
            #[cfg(feature = "nat-lab-test-hooks")]
            hooks: Default::default(),
        }
    }
    pub(crate) fn file_transfer(budget: Arc<ChannelContext>) -> Self {
        Self::new(budget, ChannelClass::File)
    }

    pub(crate) fn tcp_responder(budget: Arc<ChannelContext>, mode: TcpMode) -> Self {
        let mut channel = Self::new(budget, ChannelClass::Forwarding);
        channel.response_mode = mode;
        channel
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub(crate) fn set_test_hooks(&mut self, hooks: Arc<TestHooks>) {
        self.hooks = hooks;
    }

    pub(crate) async fn run<R, W, F>(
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
            // Authorized callers keep all accepted bytes. Stop upload, drain the
            // receive queue in order, and expose EOF only after that drain.
            self.state.lock().unwrap().progress.fin = true;
            self.deliver(&mut write, true).await?;
        }
        outcome
    }

    async fn read_local<R: AsyncRead + Unpin>(&self, read: &mut R) -> io::Result<()> {
        let mut updates = self.budget.changed.subscribe();
        let mut bytes = vec![0; CHUNK_BYTES];
        loop {
            updates.borrow_and_update();
            let result = tokio::select! {
                result = poll_fn(|cx| {
                    let mut state = self.state.lock().unwrap();
                    let mut usage = self.budget.usage.lock().unwrap();
                    if self.response_mode == TcpMode::Exchange && state.delivered_fin {
                        state.local_fin = true;
                        return Poll::Ready(Ok(0));
                    }
                    if !state.uploading || state.end() != state.sent {
                        return Poll::Pending;
                    }
                    // Retain unconfirmed bytes for recovery, bounded by the
                    // existing QUIC send-buffer capacity, not remote consumption.
                    let available = state.replay_capacity.saturating_sub(state.pending.len()).min(bytes.len());
                    if available == 0 { return Poll::Pending; }
                    let mut buffer = ReadBuf::new(&mut bytes[..available]);
                    match Pin::new(&mut *read).poll_read(cx, &mut buffer) {
                        Poll::Pending => Poll::Pending,
                        Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                        Poll::Ready(Ok(())) => {
                            let count = buffer.filled().len();
                            state.pending.extend(buffer.filled());
                            usage.send += count;
                            usage.terminal_send += self.class.terminal_bytes(count);
                            usage.file_send += self.class.file_bytes(count);
                            usage.peak_send = usage.peak_send.max(usage.send);
                            if count == 0 { state.local_fin = true; }
                            Poll::Ready(Ok(count))
                        }
                    }
                }) => result?,
                _ = updates.changed() => continue,
            };
            self.budget.notify();
            if result == 0 {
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
    pub(crate) fn begin_recovery(&self) -> n0_future::time::Instant {
        *self
            .state
            .lock()
            .unwrap()
            .recovery_deadline
            .get_or_insert_with(|| {
                #[cfg(feature = "nat-lab-test-hooks")]
                self.hooks.recovery_windows.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                n0_future::time::Instant::now()
                    + std::time::Duration::from_millis(self.budget.policy.recovery_ms)
            })
    }

    /// Reopen only this TCP channel, retaining the original target and caller
    /// on either host. A lost first receipt must never create a second target.
    pub(crate) async fn carry_tcp<T: ChannelTransport, F>(
        &self,
        target: std::net::SocketAddr,
        mode: TcpMode,
        mut transport: T,
        mut stream: ChannelStream,
        mut request: ChannelRequest,
        mut reconnect: impl FnMut(n0_future::time::Instant, ChannelRequest) -> F,
    ) -> Result<(), ChannelFailure>
    where
        F: Future<Output = Result<(T, ChannelStream, ChannelRequest), ChannelFailure>>,
    {
        let mut opening = true;
        loop {
            let result = stream.open_tcp(target, mode, &request, self.recovery_deadline()).await;
            match result {
                Ok(pair) => {
                    opening = false;
                    match self.carry(pair, &transport).await {
                        Ok(()) => return Ok(()),
                        Err(ChannelError::Business(error)) => return Err(error.into()),
                        Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
                        Err(ChannelError::NetworkInterrupted) => {}
                    }
                }
                Err(error) if error.is::<OpenReceiptLost>() => {}
                Err(error) if opening && error.is::<RecoveryExpired>() => return Err(OpenOutcomeUnknown.into()),
                Err(error) if !opening && error.is::<OpenOutcomeUnknown>() =>
                    return Err("original business channel ended".into()),
                Err(error) => return Err(error),
            }
            let at = self.begin_recovery();
            (transport, stream, request) = n0_future::time::timeout(
                at.saturating_duration_since(n0_future::time::Instant::now()),
                reconnect(at, request),
            ).await.unwrap_or_else(|_| Err(RecoveryExpired.into()))
                .map_err(|error| if opening { first_open_failure(error) } else { error })?;
        }
    }

    /// One public bounded request/response. Keep the write half open while
    /// waiting for the response; another operation may cancel this one then.
    pub(crate) async fn exchange_tcp(
        &self,
        payload: &[u8],
        expected: usize,
        network: impl Future<Output = Result<(), ChannelFailure>>,
    ) -> Result<Vec<u8>, ChannelFailure> {
        use tokio::io::AsyncReadExt;
        let (mut application, socket) = tokio::io::duplex(CHUNK_BYTES);
        let (read, write) = tokio::io::split(socket);
        let run = self.run(read, write, network);
        let exchange = async {
            application.write_all(payload).await?;
            let mut response = Vec::new();
            let mut bytes = [0; 8192];
            loop {
                let count = n0_future::time::timeout(std::time::Duration::from_secs(60), application.read(&mut bytes))
                    .await.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
                if count == 0 { return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()); }
                if response.len() + count > crate::forwarding::MAX_EXCHANGE {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "response too large").into());
                }
                response.extend_from_slice(&bytes[..count]);
                if response.len() >= expected { break; }
            }
            application.shutdown().await?;
            // Bytes already sent beyond the requested reply must not stall the
            // peer's FIN. The provider sends it after delivering our request EOF.
            tokio::io::copy(&mut application, &mut tokio::io::sink()).await?;
            Ok::<_, ChannelFailure>(response)
        };
        let ((), response) = tokio::try_join!(run, exchange)?;
        Ok(response)
    }

    /// Run an established carrier to completion, or recover its original
    /// attachment within the channel's remaining window after a network cut.
    pub(crate) async fn carry_or_reopen<T, Ready, F>(
        &self,
        stream: ChannelStream,
        transport: &T,
        reopen: impl FnOnce(n0_future::time::Instant) -> F,
    ) -> Result<Option<(T, ChannelStream)>, ChannelFailure>
    where
        T: ChannelTransport,
        F: Future<Output = Result<(T, ChannelStream, Ready), ChannelFailure>>,
    {
        match self.carry(stream, transport).await {
            Ok(()) => return Ok(None),
            Err(ChannelError::Business(error)) => return Err(error.into()),
            Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
            Err(ChannelError::NetworkInterrupted) => {}
        }
        let (transport, stream, _) = reopen(self.begin_recovery()).await?;
        Ok(Some((transport, stream)))
    }

    pub(crate) async fn accept_carrier(
        &self,
        mut stream: ChannelStream,
        transport: &impl ChannelTransport,
        before_ready: impl Future<Output = Result<(), ChannelError>>,
    ) -> Result<(), ChannelError> {
        let ready = async {
            before_ready.await?;
            stream.control.write_control(&crate::forwarding::ChannelReady::Connected { attached: true })
                .await.map_err(|error| carrier_error(transport, error))
        };
        let result = match self.recovery_deadline() {
            Some(deadline) => n0_future::time::timeout(deadline.saturating_duration_since(n0_future::time::Instant::now()), ready).await
                .unwrap_or(Err(ChannelError::RecoveryExpired)),
            None => ready.await,
        };
        if let Err(error) = result {
            stream.fence.abort(error.stop_code());
            return Err(error);
        }
        self.carry(stream, transport).await
    }

    pub(crate) async fn carry(
        &self,
        stream: ChannelStream,
        transport: &impl ChannelTransport,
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
                        .map_err(|error| carrier_error(transport, read_exact_error(error)))?;
                    self.acknowledge(Progress::decode(record).map_err(ChannelError::Business)?)?;
                    #[cfg(feature = "nat-lab-test-hooks")]
                    self.hooks.reconciliation_snapshots.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    control_send.write_all(&[APPLIED]).await
                        .map_err(|error| carrier_error(transport, error.into()))?;
                    let mut confirmation = [0];
                    control_recv.read_exact(&mut confirmation).await
                        .map_err(|error| carrier_error(transport, read_exact_error(error)))?;
                    if confirmation != [APPLIED] {
                        return Err(ChannelError::Business(invalid()));
                    }
                    Ok(())
                };
                let remaining = self.begin_recovery()
                    .saturating_duration_since(n0_future::time::Instant::now());
                tokio::select! {
                    result = n0_future::time::timeout(remaining, reconcile) =>
                        result.map_err(|_| ChannelError::RecoveryExpired)?,
                    error = stopped(&fence.data, transport) => Err(error),
                    error = stopped(&fence.control, transport) => Err(error),
                }?;
                self.state.lock().unwrap().recovery_deadline = None;
            }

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
        let mut state = self.state.lock().unwrap();
        let before = state.pending.len();
        state
            .acknowledge(progress)
            .map_err(ChannelError::Business)?;
        let count = before - state.pending.len();
        let mut usage = self.budget.usage.lock().unwrap();
        usage.send -= count;
        usage.terminal_send -= self.class.terminal_bytes(count);
        usage.file_send -= self.class.file_bytes(count);
        drop(usage);
        drop(state);
        self.budget.notify();
        Ok(())
    }

    async fn upload(
        &self,
        send: &mut iroh::endpoint::SendStream,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        let mut updates = self.budget.changed.subscribe();
        if self.state.lock().unwrap().fin_acknowledged {
            // Reconciliation proved the peer already took this direction's
            // FIN. Retire only the unused send half; Drop would issue a FIN.
            let _ = send.reset(0u32.into());
            return Ok(());
        }
        {
            let mut state = self.state.lock().unwrap();
            state.sent = state.acknowledged;
            state.replay_capacity = send.control().send_window().try_into().unwrap_or(usize::MAX);
            state.uploading = true;
        }
        let _active = ActiveUpload(self);
        self.budget.notify();
        loop {
            updates.borrow_and_update();
            match self.write_pending(send).await.map_err(|error| carrier_error(transport, error))? {
                UploadStep::Wrote => self.budget.notify(),
                UploadStep::AwaitLocalRead => { let _ = updates.changed().await; }
                UploadStep::Finish => {
                    send.finish().map_err(|error| carrier_error(transport, error.into()))?;
                    return Ok(());
                }
            }
        }
    }

    async fn write_pending<W: AsyncWrite + Unpin>(&self, write: &mut W) -> io::Result<UploadStep> {
        poll_fn(|cx| {
            let mut state = self.state.lock().unwrap();
            let offset = (state.sent - state.acknowledged) as usize;
            if offset == state.pending.len() {
                return Poll::Ready(Ok(if state.local_fin { UploadStep::Finish } else { UploadStep::AwaitLocalRead }));
            }
            // Borrow just the contiguous prefix for this poll. An ACK may trim
            // the deque while the stream is blocked; re-borrow it on wake.
            let (front, back) = state.pending.as_slices();
            let bytes = if offset < front.len() { &front[offset..] } else { &back[offset - front.len()..] };
            let bytes = &bytes[..bytes.len().min(CHUNK_BYTES)];
            match Pin::new(&mut *write).poll_write(cx, bytes) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                Poll::Ready(Ok(0)) => Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(n)) => {
                    state.sent += n as u64;
                    Poll::Ready(Ok(UploadStep::Wrote))
                }
            }
        }).await
    }

    async fn download(
        &self,
        recv: &mut iroh::endpoint::RecvStream,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        let mut updates = self.budget.changed.subscribe();
        let mut bytes = vec![0; CHUNK_BYTES];
        loop {
            updates.borrow_and_update();
            let count = tokio::select! {
                result = poll_fn(|cx| {
                    let mut state = self.state.lock().unwrap();
                    if state.progress.fin { return Poll::Ready(Ok(0)); }
                    let mut usage = self.budget.usage.lock().unwrap();
                    // Leave the rest in QUIC until the application makes room.
                    // Only this bounded handoff survives a carrier replacement.
                    let available = CHUNK_BYTES.saturating_sub(state.received.len());
                    if available == 0 {
                        use iroh::endpoint::ReadError;
                        return match std::pin::pin!(recv.received_reset()).poll(cx) {
                            Poll::Ready(Ok(Some(code))) => Poll::Ready(Err(ReadError::Reset(code).into())),
                            Poll::Ready(Err(error)) => Poll::Ready(Err(ReadError::from(error).into())),
                            _ => Poll::Pending,
                        };
                    }
                    let mut buffer = ReadBuf::new(&mut bytes[..available]);
                    match Pin::new(&mut *recv).poll_read(cx, &mut buffer) {
                        Poll::Pending => Poll::Pending,
                        Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                        Poll::Ready(Ok(())) => {
                            let count = buffer.filled().len();
                            state.received.extend(buffer.filled());
                            state.progress.accepted += count as u64;
                            state.progress.fin = count == 0;
                            usage.receive += count;
                            usage.terminal_receive += self.class.terminal_bytes(count);
                            usage.file_receive += self.class.file_bytes(count);
                            usage.peak_receive = usage.peak_receive.max(usage.receive);
                            Poll::Ready(Ok(count))
                        }
                    }
                }) => result.map_err(|error| carrier_error(transport, error))?,
                _ = updates.changed() => continue,
            };
            self.budget.notify();
            if count == 0 {
                return Ok(());
            }
        }
    }

    async fn report_progress(
        &self,
        send: &mut iroh::endpoint::SendStream,
        transport: &impl ChannelTransport,
        mut sent: Progress,
    ) -> Result<(), ChannelError> {
        let mut updates = self.budget.changed.subscribe();
        loop {
            updates.borrow_and_update();
            let (current, complete) = {
                let state = self.state.lock().unwrap();
                (
                    state.progress,
                    state.fin_acknowledged && state.delivered_fin,
                )
            };
            if current != sent {
                #[cfg(feature = "nat-lab-test-hooks")]
                if self.hooks.paused.load(std::sync::atomic::Ordering::SeqCst) {
                    self.hooks
                        .suppressed
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = updates.changed().await;
                    continue;
                }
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
            } else if complete {
                send.finish()
                    .map_err(|error| carrier_error(transport, error.into()))?;
                return Ok(());
            } else {
                let _ = updates.changed().await;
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
                .map_err(|error| carrier_error(transport, read_exact_error(error)))?;
            self.acknowledge(Progress::decode(record).map_err(ChannelError::Business)?)?;
        }
    }

    async fn deliver<W: AsyncWrite + Unpin>(
        &self,
        write: &mut W,
        draining: bool,
    ) -> io::Result<()> {
        let state = &self.state;
        let mut updates = self.budget.changed.subscribe();
        loop {
            updates.borrow_and_update();
            let (count, fin, finished) = poll_fn(|cx| {
                let mut state = state.lock().unwrap();
                if state.delivered_fin || state.received.is_empty() {
                    return Poll::Ready(Ok((0, state.progress.fin, state.delivered_fin)));
                }
                let bytes = state.received.as_slices().0;
                #[cfg(feature = "nat-lab-test-hooks")]
                let bytes = if !draining {
                    let limit = self
                        .hooks
                        .delivery_limit
                        .load(std::sync::atomic::Ordering::SeqCst);
                    if limit > 0 {
                        &bytes[..bytes
                            .len()
                            .min(limit.saturating_sub(state.progress.delivered) as usize)]
                    } else {
                        bytes
                    }
                } else {
                    bytes
                };
                #[cfg(not(feature = "nat-lab-test-hooks"))]
                let _ = draining;
                if bytes.is_empty() {
                    return Poll::Ready(Ok((0, false, false)));
                }
                // Borrow the deque only during one synchronous write poll. Publish
                // successful partial writes before yielding or replacing a carrier.
                let count = match Pin::new(&mut *write).poll_write(cx, bytes) {
                    Poll::Pending => {
                        #[cfg(feature = "nat-lab-test-hooks")]
                        self.hooks.write_waits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return Poll::Pending;
                    }
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                    Poll::Ready(Ok(count)) => count,
                };
                state.received.drain(..count);
                {
                    let mut usage = self.budget.usage.lock().unwrap();
                    usage.receive -= count;
                    usage.terminal_receive -= self.class.terminal_bytes(count);
                    usage.file_receive -= self.class.file_bytes(count);
                }
                state.progress.delivered += count as u64;
                Poll::Ready(Ok((count, false, false)))
            })
            .await?;
            if finished {
                return Ok(());
            }
            if count > 0 {
                self.budget.notify();
            } else if fin {
                write.shutdown().await?;
                state.lock().unwrap().delivered_fin = true;
                self.budget.notify();
                return Ok(());
            } else {
                let _ = updates.changed().await;
            }
        }
    }
}

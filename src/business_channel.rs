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
    data_stream::{CHUNK_BYTES, DataReader, DataStream, DataWriter},
    forwarding::ChannelRequest,
};

pub(crate) type ChannelFailure = Box<dyn std::error::Error + Send + Sync>;

/// Carrier lifetime and recoverable termination are supplied by each host adapter.
pub(crate) trait ChannelTransport {
    fn network_interrupted(&self) -> bool;
    fn closed(&self) -> impl Future<Output = ()> + Send;
}

const TERMINAL_RESERVE_BYTES: usize = 4 * 1024;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ChannelClass {
    Forwarding,
    Terminal,
}
impl ChannelClass {
    fn terminal_bytes(self, count: usize) -> usize {
        if self == Self::Terminal { count } else { 0 }
    }

    fn available(self, total: usize, terminal: usize, base_limit: usize) -> usize {
        let combined = base_limit
            .saturating_add(TERMINAL_RESERVE_BYTES)
            .saturating_sub(total);
        match self {
            Self::Forwarding => base_limit.saturating_sub(total - terminal).min(combined),
            Self::Terminal => combined,
        }
    }
}

#[derive(Default)]
struct Usage {
    send: usize,
    receive: usize,
    receive_reserved: usize,
    terminal_send: usize,
    terminal_receive: usize,
    terminal_receive_reserved: usize,
    peak_send: usize,
    peak_receive: usize,
    peak_receive_reserved: usize,
}
pub(crate) struct ChannelBudget {
    pub policy: crate::forwarding::ChannelPolicy,
    usage: Mutex<Usage>,
    changed: watch::Sender<u64>,
}
impl ChannelBudget {
    pub(crate) fn new(policy: crate::forwarding::ChannelPolicy) -> io::Result<Arc<Self>> {
        policy.validate()?;
        let (changed, _) = watch::channel(0);
        Ok(Arc::new(Self {
            policy,
            usage: Default::default(),
            changed,
        }))
    }
    pub(crate) fn notify(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }
    pub(crate) fn status(&self) -> serde_json::Value {
        let usage = self.usage.lock().unwrap();
        serde_json::json!({"send_bytes":usage.send,"receive_bytes":usage.receive,
            "receive_reserved_bytes":usage.receive_reserved,
            "terminal_reserve_bytes_per_direction":TERMINAL_RESERVE_BYTES,
            "total_limit_bytes_per_direction":self.policy.node_bytes_per_direction.saturating_add(TERMINAL_RESERVE_BYTES),
            "terminal_send_bytes":usage.terminal_send,"terminal_receive_bytes":usage.terminal_receive,
            "terminal_receive_reserved_bytes":usage.terminal_receive_reserved,
            "forwarding_send_bytes":usage.send - usage.terminal_send,
            "forwarding_receive_reserved_bytes":usage.receive_reserved - usage.terminal_receive_reserved,
            "peak_receive_reserved_bytes":usage.peak_receive_reserved,
            "peak_send_bytes":usage.peak_send,"peak_receive_bytes":usage.peak_receive,"policy":self.policy})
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
}
const DATA: u8 = 0;
const PROGRESS: u8 = 1;
const FIN: u8 = 2;
// Negotiated by a zero window in both initial PROGRESS records. Legacy peers
// always advertise their nonzero channel limit in that exchange.
const DEMAND: u8 = 3;

impl ChannelRequest {
    pub(crate) fn new(origin: crate::forwarding::ChannelOrigin) -> Self {
        Self {
            origin,
            id: hex::encode(rand::random::<[u8; 16]>()),
            resume: false,
            generation: 0,
        }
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

fn carrier_error(transport: &impl ChannelTransport, error: io::Error) -> ChannelError {
    if transport.network_interrupted() {
        ChannelError::NetworkInterrupted
    } else {
        ChannelError::Business(error)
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
    window: u64,
}
impl Progress {
    fn record(self) -> Vec<u8> {
        let mut record = vec![PROGRESS];
        record.extend_from_slice(&self.accepted.to_be_bytes());
        record.extend_from_slice(&self.delivered.to_be_bytes());
        record.push(u8::from(self.fin));
        record.extend_from_slice(&self.window.to_be_bytes());
        record
    }
    fn parse(record: &[u8]) -> io::Result<Self> {
        if record.len() != 26 || record[0] != PROGRESS || record[17] > 1 {
            return Err(invalid());
        }
        Ok(Self {
            accepted: u64::from_be_bytes(record[1..9].try_into().unwrap()),
            delivered: u64::from_be_bytes(record[9..17].try_into().unwrap()),
            fin: record[17] == 1,
            window: u64::from_be_bytes(record[18..26].try_into().unwrap()),
        })
    }
}
#[derive(Default)]
struct State {
    // Bytes stay here until the peer has accepted them into its channel buffer.
    pending: VecDeque<u8>,
    acknowledged: u64,
    remote_delivered: u64,
    remote_window: u64,
    local_fin: bool,
    fin_acknowledged: bool,
    received: VecDeque<u8>,
    // Absolute receive frontier already promised on the current carrier.
    receive_limit: u64,
    receive_demand: u64,
    // Accepted, undelivered bytes plus promises for bytes not yet received.
    receive_reserved: usize,
    credit_mode: bool,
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
            || progress.accepted > self.end()
            || progress.delivered < self.remote_delivered
            || progress.delivered > progress.accepted
            || progress.fin && (!self.local_fin || progress.accepted != self.end())
        {
            return Err(invalid());
        }
        self.pending
            .drain(..(progress.accepted - self.acknowledged) as usize);
        self.acknowledged = progress.accepted;
        self.remote_delivered = progress.delivered;
        self.remote_window = progress.window;
        self.fin_acknowledged |= progress.fin;
        Ok(())
    }
    fn new_bytes<'a>(&self, record: &'a [u8]) -> io::Result<&'a [u8]> {
        if record.len() < 9 {
            return Err(invalid());
        }
        let offset = u64::from_be_bytes(record[1..9].try_into().unwrap());
        if offset > self.progress.accepted {
            return Err(invalid());
        }
        let skipped = (self.progress.accepted - offset).min((record.len() - 9) as u64) as usize;
        Ok(&record[9 + skipped..])
    }
    fn accept(&mut self, record: &[u8], window: usize) -> io::Result<()> {
        if record.len() < 9 {
            return Err(invalid());
        }
        let offset = u64::from_be_bytes(record[1..9].try_into().unwrap());
        if offset > self.progress.accepted {
            return Err(invalid());
        }
        match record[0] {
            DATA if !self.progress.fin => {
                let bytes = self.new_bytes(record)?;
                if self.received.len() + bytes.len() > window {
                    return Err(invalid());
                }
                self.received.extend(bytes);
                self.progress.accepted += bytes.len() as u64;
            }
            FIN if record.len() == 9 && offset == self.progress.accepted => {
                self.progress.fin = true
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }
}

/// Local IO stays alive while the carrier future waits for another stream.
/// Each carry owns all old stream futures, fencing them before replacement.
pub(crate) struct BusinessChannel {
    state: Mutex<State>,
    budget: Arc<ChannelBudget>,
    class: ChannelClass,
    #[cfg(feature = "nat-lab-test-hooks")]
    hooks: Arc<TestHooks>,
}
impl Drop for BusinessChannel {
    fn drop(&mut self) {
        let state = self.state.lock().unwrap();
        let mut usage = self.budget.usage.lock().unwrap();
        usage.send -= state.pending.len();
        usage.terminal_send -= self.class.terminal_bytes(state.pending.len());
        usage.receive -= state.received.len();
        usage.terminal_receive -= self.class.terminal_bytes(state.received.len());
        usage.receive_reserved -= state.receive_reserved;
        usage.terminal_receive_reserved -= self.class.terminal_bytes(state.receive_reserved);
        drop(usage);
        self.budget.notify();
    }
}

// A retired or cancelled carrier cannot deliver bytes against its old credit.
// Keep accepted bytes charged, and release promises for bytes not yet received.
struct CarrierCredit<'a>(&'a BusinessChannel);
impl Drop for CarrierCredit<'_> {
    fn drop(&mut self) { self.0.release_receive_credit(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Connected;

    impl ChannelTransport for Connected {
        fn network_interrupted(&self) -> bool { false }
        async fn closed(&self) { std::future::pending().await }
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
        let budget = ChannelBudget::new(Default::default()).unwrap();
        let channel = BusinessChannel::new(budget, ChannelClass::Forwarding);
        let mut payload: Vec<_> = (0..256 * 1024).map(|n| (n % 251) as u8).collect();
        let range = {
            let mut state = channel.state.lock().unwrap();
            state.received = VecDeque::from(payload.clone());
            state.received.rotate_left(123);
            state.progress.accepted = payload.len() as u64;
            state.progress.fin = true;
            state.receive_reserved = payload.len();
            let (front, back) = state.received.as_slices();
            assert!(!back.is_empty(), "exercise both deque segments");
            back.as_ptr() as usize..front.as_ptr() as usize + front.len()
        };
        payload.rotate_left(123);
        {
            let mut usage = channel.budget.usage.lock().unwrap();
            usage.receive = payload.len();
            usage.receive_reserved = payload.len();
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

    #[tokio::test]
    async fn nonzero_window_peer_keeps_the_original_records_and_delivers_both_directions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let channel = BusinessChannel::new(ChannelBudget::new(Default::default()).unwrap(), ChannelClass::Forwarding);
        let (stream, mut outbound, mut inbound) = DataStream::local(1024);
        let (mut application, mut writer) = tokio::io::duplex(1024);
        let input = b"legacy outgoing bytes";
        let reply = b"legacy reply";
        let peer = async {
            assert_eq!(outbound.read_u32().await.unwrap(), 26);
            let mut initial = [0; 26];
            outbound.read_exact(&mut initial).await.unwrap();
            assert_eq!(Progress::parse(&initial).unwrap().window, 0);
            let legacy = Progress {
                window: 256 * 1024,
                ..Default::default()
            };
            inbound.write_u32(26).await.unwrap();
            inbound.write_all(&legacy.record()).await.unwrap();
            let mut observed = Vec::new();
            while observed.len() < input.len() {
                let len = outbound.read_u32().await.unwrap() as usize;
                let mut record = vec![0; len];
                outbound.read_exact(&mut record).await.unwrap();
                match record[0] {
                    PROGRESS => assert_eq!(Progress::parse(&record).unwrap().window, 256 * 1024),
                    DATA => {
                        assert_eq!(
                            u64::from_be_bytes(record[1..9].try_into().unwrap()),
                            observed.len() as u64
                        );
                        observed.extend_from_slice(&record[9..]);
                    }
                    _ => panic!("unexpected record sent to the original-window peer"),
                }
            }
            assert_eq!(observed, input);
            let data = [vec![DATA], 0u64.to_be_bytes().to_vec(), reply.to_vec()].concat();
            inbound.write_u32(data.len() as u32).await.unwrap();
            inbound.write_all(&data).await.unwrap();
            let progress = Progress {
                accepted: input.len() as u64,
                delivered: input.len() as u64,
                ..legacy
            };
            inbound.write_u32(26).await.unwrap();
            inbound.write_all(&progress.record()).await.unwrap();
        };
        let mut local_read = input.as_slice();
        let local = async {
            tokio::join!(
                channel.read_local(&mut local_read),
                channel.deliver(&mut writer, false),
                channel.carry(stream, &Connected)
            )
        };
        let mut actual = vec![0; reply.len()];
        tokio::select! {
            _ = local => panic!("carrier ended before legacy delivery"),
            result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(peer, application.read_exact(&mut actual)).1.unwrap();
                while channel.budget.usage.lock().unwrap().send != 0 {
                    tokio::task::yield_now().await;
                }
            }) => result.expect("original-window peer stalled"),
        }
        assert_eq!(actual, reply);
        assert_eq!(channel.budget.status()["send_bytes"], 0);
        assert_eq!(channel.budget.status()["receive_bytes"], 0);
    }

    #[tokio::test]
    async fn terminal_reserve_is_shared_and_borrows_released_base_send_capacity() {
        let budget = ChannelBudget::new(crate::forwarding::ChannelPolicy {
            channel_bytes: 4096,
            node_bytes_per_direction: 8192,
            ..Default::default()
        })
        .unwrap();
        let first = BusinessChannel::new(budget.clone(), ChannelClass::Forwarding);
        let second = BusinessChannel::new(budget.clone(), ChannelClass::Forwarding);
        for channel in [&first, &second] {
            let mut input = &[1; 4096][..];
            let mut read = Box::pin(channel.read_local(&mut input));
            assert!(futures_util::poll!(read.as_mut()).is_pending());
            assert_eq!(channel.state.lock().unwrap().pending.len(), 4096);
        }
        let blocked_forwarding = BusinessChannel::new(budget.clone(), ChannelClass::Forwarding);
        let mut forwarding_input = &[2; 1][..];
        let mut forwarding_read = Box::pin(blocked_forwarding.read_local(&mut forwarding_input));
        assert!(futures_util::poll!(forwarding_read.as_mut()).is_pending());
        assert_eq!(blocked_forwarding.state.lock().unwrap().pending.len(), 0);
        let terminals: Vec<_> = (0..3)
            .map(|_| BusinessChannel::new(budget.clone(), ChannelClass::Terminal))
            .collect();
        for (index, channel) in terminals.iter().enumerate() {
            let mut input = &[3; 2048][..];
            let mut read = Box::pin(channel.read_local(&mut input));
            let result = futures_util::poll!(read.as_mut());
            if index == 2 {
                assert!(result.is_pending());
            }
            assert_eq!(
                channel.state.lock().unwrap().pending.len(),
                if index < 2 { 2048 } else { 0 }
            );
        }
        assert_eq!(budget.status()["send_bytes"], 8192 + 4096);
        drop(first);
        let mut input = &[4; 4096][..];
        let mut third_read = Box::pin(terminals[2].read_local(&mut input));
        assert!(futures_util::poll!(third_read.as_mut()).is_pending());
        assert_eq!(terminals[2].state.lock().unwrap().pending.len(), 4096);
        assert_eq!(budget.status()["terminal_send_bytes"], 8192);
        assert_eq!(budget.status()["forwarding_send_bytes"], 4096);
        drop(third_read);
        drop(terminals);
        assert!(futures_util::poll!(forwarding_read.as_mut()).is_ready());
        drop(forwarding_read);
        drop(blocked_forwarding);
        drop(second);
        assert_eq!(budget.status()["send_bytes"], 0);
    }

    #[test]
    fn terminal_receive_reservations_share_one_extra_pool_and_release_on_reconnect() {
        let budget = ChannelBudget::new(crate::forwarding::ChannelPolicy {
            channel_bytes: 4096,
            node_bytes_per_direction: 8192,
            ..Default::default()
        })
        .unwrap();
        let forwarding: Vec<_> = (0..2)
            .map(|_| BusinessChannel::new(budget.clone(), ChannelClass::Forwarding))
            .collect();
        let terminals: Vec<_> = (0..2)
            .map(|_| BusinessChannel::new(budget.clone(), ChannelClass::Terminal))
            .collect();
        for channel in forwarding.iter().chain(terminals.iter()) {
            channel.state.lock().unwrap().receive_demand = 4096;
            channel.grant_receive_credit();
        }
        assert_eq!(budget.status()["receive_reserved_bytes"], 12288);
        assert_eq!(terminals[0].state.lock().unwrap().receive_reserved, 4096);
        assert_eq!(terminals[1].state.lock().unwrap().receive_reserved, 0);
        terminals[0].release_receive_credit();
        terminals[1].grant_receive_credit();
        assert_eq!(terminals[1].state.lock().unwrap().receive_reserved, 4096);
        assert_eq!(budget.status()["terminal_receive_reserved_bytes"], 4096);
        drop(forwarding);
        terminals[0].state.lock().unwrap().receive_demand = 4096;
        terminals[0].grant_receive_credit();
        assert_eq!(budget.status()["terminal_receive_reserved_bytes"], 8192);
        drop(terminals);
        assert_eq!(budget.status()["receive_reserved_bytes"], 0);
        assert_eq!(budget.status()["terminal_receive_reserved_bytes"], 0);
    }

    #[tokio::test]
    async fn resumed_carrier_advertises_window_freed_during_handshake() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let budget = ChannelBudget::new(crate::forwarding::ChannelPolicy {
            channel_bytes: 1,
            ..Default::default()
        }).unwrap();
        let channel = BusinessChannel::new(budget, ChannelClass::Forwarding);
        {
            let mut state = channel.state.lock().unwrap();
            state.received.push_back(42);
            state.progress.accepted = 1;
            state.receive_reserved = 1;
            let mut usage = channel.budget.usage.lock().unwrap();
            usage.receive = 1;
            usage.receive_reserved = 1;
        }
        channel.begin_recovery();
        let (stream, mut outbound, mut inbound) = DataStream::local(128);
        let (mut application, mut writer) = tokio::io::duplex(1);
        let peer = async {
            let mut frame = [0; 26];
            assert_eq!(outbound.read_u32().await.unwrap(), 26);
            outbound.read_exact(&mut frame).await.unwrap();
            assert_eq!(Progress::parse(&frame).unwrap().delivered, 0);
            let drain = channel.deliver(&mut writer, false);
            tokio::pin!(drain);
            tokio::select! {
                biased;
                _ = &mut drain => panic!("channel closed before delivering progress"),
                byte = application.read_u8() => assert_eq!(byte.unwrap(), 42),
            }
            inbound.write_u32(26).await.unwrap();
            inbound.write_all(&Progress::default().record()).await.unwrap();
            assert_eq!(outbound.read_u32().await.unwrap(), 26);
            outbound.read_exact(&mut frame).await.unwrap();
            assert_eq!(Progress::parse(&frame).unwrap().delivered, 1);
        };
        tokio::select! {
            _ = channel.carry(stream, &Connected) => panic!("carrier ended"),
            result = tokio::time::timeout(std::time::Duration::from_secs(2), peer) => {
                result.expect("peer still sees a full receive window");
            }
        }
    }

    #[tokio::test]
    async fn reserved_receive_pool_does_not_stop_reverse_progress() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let policy = crate::forwarding::ChannelPolicy {
            channel_bytes: 65536, node_bytes_per_direction: 98304, ..Default::default()
        };
        let a = BusinessChannel::new(ChannelBudget::new(policy.clone()).unwrap(), ChannelClass::Forwarding);
        let b = BusinessChannel::new(ChannelBudget::new(policy).unwrap(), ChannelClass::Forwarding);
        // Other channels own all of A's receive promises.
        a.budget.usage.lock().unwrap().receive_reserved = 98304;
        b.state.lock().unwrap().pending.extend(b"blocked download");
        b.budget.usage.lock().unwrap().send = 16;
        let (stream_a, mut out_a, mut in_a) = DataStream::local(CHUNK_BYTES);
        let (stream_b, mut out_b, mut in_b) = DataStream::local(CHUNK_BYTES);
        let (mut app_upload, mut local_read) = tokio::io::duplex(CHUNK_BYTES);
        let (mut app_download, mut local_write) = tokio::io::duplex(CHUNK_BYTES);
        let count = 3 * 65536;
        let payload: Vec<_> = (0..count).map(|n| (n % 251) as u8).collect();
        let mut observed = vec![0; count];
        let channels = async {
            let _ = tokio::join!(
                a.carry(stream_a, &Connected), b.carry(stream_b, &Connected),
                a.read_local(&mut local_read), b.deliver(&mut local_write, false),
                tokio::io::copy(&mut out_a, &mut in_b), tokio::io::copy(&mut out_b, &mut in_a)
            );
        };
        tokio::select! {
            _ = channels => panic!("carriers ended before reverse delivery"),
            result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::try_join!(app_upload.write_all(&payload), app_download.read_exact(&mut observed)).unwrap();
            }) => result.expect("reverse transfer blocked on receive reservations"),
        }
        assert_eq!(observed, payload);
        assert_eq!(a.budget.usage.lock().unwrap().receive_reserved, 98304);
    }

}
impl BusinessChannel {
    pub(crate) fn new(budget: Arc<ChannelBudget>, class: ChannelClass) -> Self {
        Self {
            state: Mutex::new(State {
                progress: Progress {
                    window: budget.policy.channel_bytes as u64,
                    ..Default::default()
                },
                ..Default::default()
            }),
            budget,
            class,
            #[cfg(feature = "nat-lab-test-hooks")]
            hooks: Default::default(),
        }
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
                    let available = self.budget.policy.channel_bytes.saturating_sub((state.end() - state.remote_delivered) as usize)
                        .min(self.class.available(usage.send, usage.terminal_send, self.budget.policy.node_bytes_per_direction)).min(bytes.len());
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

    pub(crate) fn recovery_deadline(&self) -> Option<n0_future::time::Instant> {
        self.state.lock().unwrap().recovery_deadline
    }

    /// All retries after the same interruption share the original window.
    pub(crate) fn begin_recovery(&self) -> n0_future::time::Instant {
        *self.state.lock().unwrap().recovery_deadline.get_or_insert_with(|| {
            n0_future::time::Instant::now()
                + std::time::Duration::from_millis(self.budget.policy.recovery_ms)
        })
    }

    /// Run an established carrier to completion, or recover its original
    /// attachment within the channel's remaining window after a network cut.
    pub(crate) async fn carry_or_reopen<T, Ready, F>(
        &self,
        stream: DataStream,
        transport: &T,
        reopen: impl FnOnce(n0_future::time::Instant) -> F,
    ) -> Result<Option<(T, DataStream)>, ChannelFailure>
    where
        T: ChannelTransport,
        F: Future<Output = Result<(T, DataStream, Ready), ChannelFailure>>,
    {
        match self.carry(stream, transport).await {
            Ok(()) => return Ok(None),
            Err(ChannelError::Business(error)) => return Err(error.into()),
            Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
            Err(ChannelError::NetworkInterrupted) => {}
        }
        let deadline = self.begin_recovery();
        let (transport, stream, _) = n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            reopen(deadline),
        ).await.map_err(|_| RecoveryExpired)??;
        Ok(Some((transport, stream)))
    }

    pub(crate) async fn carry(
        &self,
        mut stream: DataStream,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        self.release_receive_credit();
        let _credit = CarrierCredit(self);
        // The first window is capability negotiation, not new receive credit.
        // accepted/delivered still carry the original channel's exact progress.
        let mut advertised = self.state.lock().unwrap().progress;
        advertised.window = 0;
        let handshake = async {
            stream
                .write_channel_record(&advertised.record())
                .await
                .map_err(|e| carrier_error(transport, e))?;
            let peer = stream
                .read_channel_record()
                .await
                .map_err(|e| carrier_error(transport, e))?;
            let peer = Progress::parse(&peer).map_err(ChannelError::Business)?;
            self.acknowledge(peer)?;
            Ok::<_, ChannelError>(peer.window == 0)
        };
        let credit_mode = if let Some(at) = self.recovery_deadline() {
            n0_future::time::timeout(
                at.saturating_duration_since(n0_future::time::Instant::now()),
                handshake,
            )
            .await
            .map_err(|_| ChannelError::RecoveryExpired)??
        } else {
            handshake.await?
        };
        {
            let mut state = self.state.lock().unwrap();
            state.recovery_deadline = None;
            state.credit_mode = credit_mode;
            if !credit_mode { state.progress.window = self.budget.policy.channel_bytes as u64; }
        }
        let (send, recv) = stream.split();
        self.budget.notify();
        tokio::select! {
            result = async { tokio::try_join!(self.upload(send, transport, advertised, credit_mode), self.download(recv, transport, credit_mode))?; Ok(()) } => result,
            _ = transport.closed() => Err(carrier_error(transport, io::Error::new(io::ErrorKind::ConnectionAborted, "business carrier ended"))),
        }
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
        drop(usage);
        drop(state);
        self.budget.notify();
        Ok(())
    }
    async fn upload(
        &self,
        mut send: DataWriter,
        transport: &impl ChannelTransport,
        mut last_progress: Progress,
        credit_mode: bool,
    ) -> Result<(), ChannelError> {
        let mut updates = self.budget.changed.subscribe();
        let state = &self.state;
        let mut cursor = state.lock().unwrap().acknowledged;
        let mut requested = cursor;
        let mut fin_sent = false;
        #[cfg(feature = "nat-lab-test-hooks")]
        let mut sent_progress = last_progress;
        loop {
            updates.borrow_and_update();
            let (record, complete) = {
                let state = state.lock().unwrap();
                let record = if state.progress != last_progress {
                    last_progress = state.progress;
                    Some(last_progress.record())
                } else if credit_mode && state.end() > requested {
                    requested = state.end();
                    let mut record = vec![DEMAND];
                    record.extend_from_slice(&requested.to_be_bytes());
                    Some(record)
                } else if cursor
                    < state
                        .end()
                        .min(state.remote_delivered.saturating_add(state.remote_window))
                {
                    let count = (state
                        .end()
                        .min(state.remote_delivered.saturating_add(state.remote_window))
                        - cursor)
                        .min((CHUNK_BYTES - 9) as u64) as usize;
                    let mut record = vec![DATA];
                    record.extend_from_slice(&cursor.to_be_bytes());
                    record.extend(
                        state
                            .pending
                            .iter()
                            .skip((cursor - state.acknowledged) as usize)
                            .take(count),
                    );
                    cursor += count as u64;
                    Some(record)
                } else if state.local_fin && cursor == state.end() && !fin_sent {
                    fin_sent = true;
                    let mut record = vec![FIN];
                    record.extend_from_slice(&state.end().to_be_bytes());
                    Some(record)
                } else {
                    None
                };
                (
                    record,
                    state.fin_acknowledged
                        && state.delivered_fin
                        && state.progress == last_progress,
                )
            };
            if let Some(record) = record {
                #[cfg(feature = "nat-lab-test-hooks")]
                let record = if record[0] == PROGRESS {
                    let mut progress = last_progress;
                    if self.hooks.paused.load(std::sync::atomic::Ordering::SeqCst) {
                        // Lose acceptance/delivery ACKs while still granting
                        // credit, so the DATA whose ACK is lost can arrive.
                        if progress.accepted != sent_progress.accepted
                            || progress.delivered != sent_progress.delivered
                            || progress.fin != sent_progress.fin
                        {
                            self.hooks.suppressed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        progress.window = progress.delivered.saturating_add(progress.window)
                            .saturating_sub(sent_progress.delivered);
                        progress.accepted = sent_progress.accepted;
                        progress.delivered = sent_progress.delivered;
                        progress.fin = sent_progress.fin;
                        if progress == sent_progress { continue; }
                    }
                    sent_progress = progress;
                    progress.record()
                } else { record };
                send.write_chunk_without_timeout(&record)
                    .await
                    .map_err(|e| carrier_error(transport, e))?;
                continue;
            }
            if complete {
                send.finish().map_err(|e| carrier_error(transport, e))?;
                return Ok(());
            }
            let _ = updates.changed().await;
        }
    }
    fn release_receive_credit(&self) {
        let mut state = self.state.lock().unwrap();
        let mut usage = self.budget.usage.lock().unwrap();
        usage.receive_reserved -= state.receive_reserved - state.received.len();
        usage.terminal_receive_reserved -= self.class.terminal_bytes(state.receive_reserved - state.received.len());
        state.receive_reserved = state.received.len();
        state.receive_limit = state.progress.accepted;
        state.receive_demand = state.progress.accepted;
        state.credit_mode = true;
        state.progress.window = state.receive_limit - state.progress.delivered;
        drop(usage);
        drop(state);
        self.budget.notify();
    }

    fn grant_receive_credit(&self) {
        let mut state = self.state.lock().unwrap();
        let mut usage = self.budget.usage.lock().unwrap();
        let target = state.receive_demand.min(state.progress.delivered
            .saturating_add(self.budget.policy.channel_bytes as u64));
        let grant = target.saturating_sub(state.receive_limit)
            .min((self.class.available(usage.receive_reserved, usage.terminal_receive_reserved, self.budget.policy.node_bytes_per_direction)) as u64) as usize;
        if grant == 0 { return; }
        state.receive_limit += grant as u64;
        state.receive_reserved += grant;
        state.progress.window = state.receive_limit - state.progress.delivered;
        usage.receive_reserved += grant;
        usage.terminal_receive_reserved += self.class.terminal_bytes(grant);
        usage.peak_receive_reserved = usage.peak_receive_reserved.max(usage.receive_reserved);
        drop(usage);
        drop(state);
        self.budget.notify();
    }

    async fn download(
        &self,
        mut recv: DataReader,
        transport: &impl ChannelTransport,
        credit_mode: bool,
    ) -> Result<(), ChannelError> {
        if !credit_mode { return self.download_legacy(recv, transport).await; }
        let mut updates = self.budget.changed.subscribe();
        loop {
            // Preserve partial framing while other channels release credit.
            let read = recv.read_chunk_without_timeout();
            tokio::pin!(read);
            let record = loop {
                updates.borrow_and_update();
                self.grant_receive_credit();
                tokio::select! {
                    result = &mut read => break result.map_err(|e| carrier_error(transport, e))?,
                    _ = updates.changed() => {},
                }
            };
            let Some(record) = record else {
                return if self.state.lock().unwrap().progress.fin { Ok(()) }
                    else { Err(ChannelError::Business(invalid())) };
            };
            match record.first() {
                Some(&PROGRESS) => self.acknowledge(
                    Progress::parse(&record).map_err(ChannelError::Business)?)?,
                Some(&DEMAND) if record.len() == 9 => {
                    let end = u64::from_be_bytes(record[1..9].try_into().unwrap());
                    let mut state = self.state.lock().unwrap();
                    state.receive_demand = state.receive_demand.max(end);
                }
                Some(&DATA) => {
                    let mut state = self.state.lock().unwrap();
                    let count = state.new_bytes(&record).map_err(ChannelError::Business)?.len();
                    if count as u64 > state.receive_limit - state.progress.accepted {
                        return Err(ChannelError::Business(invalid()));
                    }
                    state.accept(&record, self.budget.policy.channel_bytes)
                        .map_err(ChannelError::Business)?;
                    let mut usage = self.budget.usage.lock().unwrap();
                    usage.receive += count;
                            usage.terminal_receive += self.class.terminal_bytes(count);
                    usage.peak_receive = usage.peak_receive.max(usage.receive);
                    drop(usage);
                    drop(state);
                    self.budget.notify();
                }
                Some(&FIN) => {
                    self.state.lock().unwrap().accept(&record, self.budget.policy.channel_bytes)
                        .map_err(ChannelError::Business)?;
                    self.budget.notify();
                }
                _ => return Err(ChannelError::Business(invalid())),
            }
        }
    }

    async fn download_legacy(
        &self,
        mut recv: DataReader,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        let mut updates = self.budget.changed.subscribe();
        loop {
            let record = recv
                .read_chunk_without_timeout()
                .await
                .map_err(|e| carrier_error(transport, e))?;
            let Some(record) = record else {
                return if self.state.lock().unwrap().progress.fin {
                    Ok(())
                } else {
                    Err(ChannelError::Business(invalid()))
                };
            };
            if record.first() == Some(&PROGRESS) {
                self.acknowledge(Progress::parse(&record).map_err(ChannelError::Business)?)?;
            } else {
                loop {
                    updates.borrow_and_update();
                    let (accepted, changed) = {
                        let mut state = self.state.lock().unwrap();
                        let mut usage = self.budget.usage.lock().unwrap();
                        if record.first() == Some(&DATA) {
                            let bytes = state.new_bytes(&record).map_err(ChannelError::Business)?;
                            let count = bytes
                                .len()
                                .min(self.class.available(usage.receive_reserved, usage.terminal_receive_reserved, self.budget.policy.node_bytes_per_direction))
                                .min(self.budget.policy.channel_bytes - state.received.len());
                            let complete = count == bytes.len();
                            let mut part = vec![DATA];
                            part.extend_from_slice(&state.progress.accepted.to_be_bytes());
                            part.extend_from_slice(&bytes[..count]);
                            state
                                .accept(&part, self.budget.policy.channel_bytes)
                                .map_err(ChannelError::Business)?;
                            usage.receive += count;
                            usage.terminal_receive += self.class.terminal_bytes(count);
                            usage.receive_reserved += count;
                            usage.terminal_receive_reserved += self.class.terminal_bytes(count);
                            state.receive_reserved += count;
                            usage.peak_receive = usage.peak_receive.max(usage.receive);
                            usage.peak_receive_reserved = usage.peak_receive_reserved.max(usage.receive_reserved);
                            (complete, count > 0)
                        } else {
                            state
                                .accept(&record, self.budget.policy.channel_bytes)
                                .map_err(ChannelError::Business)?;
                            (true, true)
                        }
                    };
                    if changed {
                        self.budget.notify();
                    }
                    if accepted {
                        break;
                    }
                    let _ = updates.changed().await;
                }
                self.budget.notify();
            }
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
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                    Poll::Ready(Ok(count)) => count,
                };
                state.received.drain(..count);
                {
                    let mut usage = self.budget.usage.lock().unwrap();
                    usage.receive -= count;
                    usage.terminal_receive -= self.class.terminal_bytes(count);
                    usage.receive_reserved -= count;
                    usage.terminal_receive_reserved -= self.class.terminal_bytes(count);
                }
                state.receive_reserved -= count;
                state.progress.delivered += count as u64;
                if state.credit_mode {
                    state.progress.window = state.receive_limit - state.progress.delivered;
                }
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

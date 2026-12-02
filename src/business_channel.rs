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

#[path = "business_channel/terminal_credit.rs"]
mod terminal_credit;
use terminal_credit::{TerminalReceive, TerminalReceivers};

pub(crate) type ChannelFailure = Box<dyn std::error::Error + Send + Sync>;

/// Carrier lifetime and recoverable termination are supplied by each host adapter.
pub(crate) trait ChannelTransport {
    fn network_interrupted(&self) -> bool;

    fn application_stop(&self, _code: u64) -> bool {
        false
    }
}

const TERMINAL_RESERVE_BYTES: usize = 4 * 1024;
const FILE_CHANNEL_BYTES: usize = 1280 * 1024;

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

    fn release_receive_promise(self, usage: &mut Usage, count: usize) {
        usage.receive_promised -= count;
        usage.file_receive_promised -= self.file_bytes(count);
    }

    fn available(self, total: usize, terminal: usize, base_limit: usize) -> usize {
        let combined = base_limit
            .saturating_add(TERMINAL_RESERVE_BYTES)
            .saturating_sub(total);
        match self {
            Self::Forwarding | Self::File => base_limit.saturating_sub(total - terminal).min(combined),
            Self::Terminal => combined,
        }
    }
}

#[derive(Default)]
struct Usage {
    send: usize,
    receive: usize,
    terminal_send: usize,
    file_send: usize,
    terminal_receive: usize,
    file_receive: usize,
    receive_promised: usize,
    terminal_receive_promised: usize,
    file_receive_promised: usize,
    receive_quic: usize,
    base_receive_waiters: usize,
    file_receive_waiters: usize,
    terminal_receive_waiters: usize,
    terminal_receivers: TerminalReceivers,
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
    fn channel_bytes(&self, class: ChannelClass) -> usize {
        match class {
            ChannelClass::File => FILE_CHANNEL_BYTES.min(self.policy.node_bytes_per_direction),
            ChannelClass::Terminal | ChannelClass::Forwarding => self.policy.channel_bytes,
        }
    }

    pub(crate) fn notify(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }
    pub(crate) fn status(&self) -> serde_json::Value {
        let usage = self.usage.lock().unwrap();
        let reserved = usage.receive + usage.receive_promised;
        let terminal_reserved = usage.terminal_receive + usage.terminal_receive_promised;
        let file_reserved = usage.file_receive + usage.file_receive_promised;
        // QUIC accounts up to the highest observed offsets, including holes.
        // Its complement is not a count of unique missing wire bytes. The cap
        // uses the full reservation, independent of this diagnostic split.
        serde_json::json!({
            "send_bytes": usage.send,
            "receive_bytes": usage.receive,
            "receive_reserved_bytes": reserved,
            "receive_promised_not_arrived_bytes": usage.receive_promised - usage.receive_quic,
            "receive_quic_accounted_bytes": usage.receive_quic,
            "file_channel_bytes_per_direction": self.channel_bytes(ChannelClass::File),
            "terminal_reserve_bytes_per_direction": TERMINAL_RESERVE_BYTES,
            "total_limit_bytes_per_direction": self.policy.node_bytes_per_direction.saturating_add(TERMINAL_RESERVE_BYTES),
            "terminal_send_bytes": usage.terminal_send,
            "terminal_receive_bytes": usage.terminal_receive,
            "terminal_receive_reserved_bytes": terminal_reserved,
            "terminal_quic_arrived_offset": usage.terminal_receivers.arrived(),
            "forwarding_receive_waiters": usage.base_receive_waiters - usage.file_receive_waiters,
            "file_receive_waiters": usage.file_receive_waiters,
            "terminal_receive_waiters": usage.terminal_receive_waiters,
            "terminal_settled_epochs": usage.terminal_receivers.settled_epochs(),
            "terminal_receive_need_frames": usage.terminal_receivers.need_frames(),
            "terminal_send_grant_frames": usage.terminal_receivers.grant_frames(),
            "forwarding_send_bytes": usage.send - usage.terminal_send - usage.file_send,
            "forwarding_receive_reserved_bytes": reserved - terminal_reserved - file_reserved,
            "file_send_bytes": usage.file_send,
            "file_receive_reserved_bytes": file_reserved,
            "peak_receive_reserved_bytes": usage.peak_receive_reserved,
            "peak_send_bytes": usage.peak_send,
            "peak_receive_bytes": usage.peak_receive,
            "policy": self.policy
        })
    }
}
/// A receive lease transfers quota into the retained channel on acceptance.
/// Cancellation fences the old carrier before these promises become reusable.
struct ReceiveLease<'a> {
    budget: &'a Arc<ChannelBudget>,
    control: iroh::endpoint::StreamControl,
    class: ChannelClass,
    granted: u64,
    taken: u64,
    queued: usize,
    waiting: bool,
    window: usize,
    file_window_delivered: u64,
    first_file_window: bool,
}

impl<'a> ReceiveLease<'a> {
    fn new(budget: &'a Arc<ChannelBudget>, control: iroh::endpoint::StreamControl, prefix: u64, class: ChannelClass) -> Self {
        Self {
            budget,
            control,
            class,
            granted: prefix,
            taken: prefix,
            queued: 0,
            waiting: false,
            window: 0,
            file_window_delivered: 0,
            first_file_window: false,
        }
    }

    fn unaccepted(&self) -> usize {
        (self.granted - self.taken) as usize
    }

    fn change_waiting(&mut self, usage: &mut Usage, waiting: bool) -> bool {
        if self.waiting == waiting {
            return false;
        }
        if waiting {
            usage.base_receive_waiters += 1;
            usage.file_receive_waiters += self.class.file_bytes(1);
        } else {
            usage.base_receive_waiters -= 1;
            usage.file_receive_waiters -= self.class.file_bytes(1);
        }
        self.waiting = waiting;
        true
    }

    fn replace_queued(&mut self, usage: &mut Usage, queued: usize) {
        usage.receive_quic = usage.receive_quic - self.queued + queued;
        self.queued = queued;
    }


    fn accept(&mut self, count: usize, usage: &mut Usage) {
        assert!(
            count <= self.unaccepted(),
            "QUIC accepted beyond the node receive lease"
        );
        self.class.release_receive_promise(usage, count);
        self.taken += count as u64;
        self.replace_queued(usage, self.queued.saturating_sub(count));
    }

    fn refresh(&mut self, state: &State, usage: &mut Usage) {
        let Some(remote) = self.control.member_receive_credit() else {
            return;
        };
        // A returned epoch preserves its actually spent prefix, including
        // still in-flight offsets. Only unspent credit is reusable.
        let mut notify = false;
        if remote.granted < self.granted {
            self.class.release_receive_promise(usage, (self.granted - remote.granted) as usize);
            self.granted = remote.granted;
            notify = true;
        }
        let queued = remote.arrived.saturating_sub(self.taken) as usize;
        self.replace_queued(usage, queued);
        let requested = remote.requested.saturating_sub(self.granted) as usize;
        // A newly authorized file transfer already requests an initial exchange.
        // Use the ordinary starting window once, without waiting for its NEED.
        // A competing waiter still takes priority over an unused opening grant.
        let initial_file_demand = std::mem::take(&mut self.first_file_window);
        let total = usage.receive + usage.receive_promised;
        let terminal = usage.terminal_receive + usage.terminal_receive_promised;
        let base = self.budget.policy.node_bytes_per_direction;
        let limit = self.budget.channel_bytes(self.class);
        let room = limit.saturating_sub(state.received.len() + self.unaccepted());
        let pool_room = ChannelClass::Forwarding.available(total, terminal, base);
        let other_waiters = usage.base_receive_waiters > usize::from(self.waiting) || usage.terminal_receive_waiters != 0;
        let available = pool_room.min(room);
        let grant = if remote.recalling {
            self.window = 0;
            0
        } else if other_waiters {
            // Competing streams can reclaim idle credit only after the sender
            // settles it. Do not warm this stream again without new demand.
            self.window = 0;
            if requested == 0 && self.granted > remote.arrived {
                self.control.recall_member_receive();
            }
            requested.min(available)
        } else {
            let remaining = self.unaccepted();
            let half_window = self.window.div_ceil(2);
            let warming_file = self.class == ChannelClass::File && self.window < limit;
            // A pipelined NEED can fill unused credit before the previous
            // data arrives. Use delivered bytes, not unused promises, to
            // tell whether the file has worked through half this window.
            let grow_file = warming_file
                && self.window != 0
                && state.progress.delivered - self.file_window_delivered >= half_window as u64;
            // Once a file window is warm, return credit in record-sized
            // batches rather than waiting half a window per round trip.
            let file_refill = (self.class == ChannelClass::File && self.window == limit)
                .then(|| CHUNK_BYTES.min(half_window));
            let refill_at = self.window - file_refill.unwrap_or(half_window);
            let has_demand = requested > 0 || initial_file_demand;
            let next_window = if self.window == 0 && has_demand {
                CHUNK_BYTES.min(limit)
            } else if grow_file || !warming_file && self.window > 0 && remaining <= refill_at {
                self.window.saturating_mul(2).min(limit)
            } else {
                0
            };
            // Refill an active stream while it can still send. Batch freed
            // space rather than emitting a grant for every consumed packet.
            let refill = next_window.saturating_sub(remaining).min(available);
            let batch = file_refill.unwrap_or(next_window.div_ceil(2));
            if grow_file || refill != 0 && (has_demand || refill >= batch) {
                if grow_file {
                    self.file_window_delivered += half_window as u64;
                } else if warming_file && self.window == 0 {
                    self.file_window_delivered = state.progress.delivered;
                }
                self.window = next_window;
                requested.min(available).max(refill)
            } else {
                requested.min(available)
            }
        };
        if grant != 0 {
            self.granted += grant as u64;
            usage.receive_promised += grant;
            usage.file_receive_promised += self.class.file_bytes(grant);
            usage.peak_receive_reserved = usage.peak_receive_reserved.max(total + grant);
            self.control.grant_member_receive(self.granted);
        }
        notify |= self.change_waiting(usage, requested > grant && room > grant && pool_room <= grant);
        if notify {
            self.budget.notify();
        }
    }
}

impl Drop for ReceiveLease<'_> {
    fn drop(&mut self) {
        // STOP is only a local fence. The peer may still legally submit offsets
        // up to its grant until it settles the epoch, sends FIN/RESET, or disconnects.
        let current = self.control.member_receive_credit();
        let accepted = self.taken;
        let held = current.map_or(0, |c| c.unaccepted_at_retirement(accepted) as usize);
        let mut usage = self.budget.usage.lock().unwrap();
        self.class.release_receive_promise(&mut usage, self.unaccepted() - held);
        self.replace_queued(&mut usage, 0);
        self.change_waiting(&mut usage, false);
        drop(usage);
        self.budget.notify();
        if let Some(mut previous) = current.filter(|_| held != 0) {
            let budget = self.budget.clone();
            let control = self.control.clone();
            let class = self.class;
            control.recall_member_receive();
            n0_future::task::spawn(async move {
                let mut held = held;
                loop {
                    let next = control.retired_member_receive_changed(previous).await;
                    let remaining = next.map_or(0, |c| c.unaccepted_at_retirement(accepted) as usize);
                    if remaining < held {
                        class.release_receive_promise(&mut budget.usage.lock().unwrap(), held - remaining);
                        budget.notify();
                    }
                    if remaining == 0 { break; }
                    previous = next.expect("unsettled receive grant");
                    held = remaining;
                }
            });
        }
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
            || progress.accepted > self.end()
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
    budget: Arc<ChannelBudget>,
    class: ChannelClass,
    response_mode: TcpMode,
    prime_file_transfer: bool,
    #[cfg(feature = "nat-lab-test-hooks")]
    hooks: Arc<TestHooks>,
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

    #[cfg(not(target_arch = "wasm32"))]
    async fn credit_carrier(
        client: &iroh::endpoint::MemberConnection,
        server: &iroh::endpoint::MemberConnection,
        terminal: bool,
    ) -> (iroh::endpoint::MemberStream, iroh::endpoint::MemberStream) {
        let local = client.open_bi().await.unwrap();
        let remote = server.accept_bi().await.unwrap();
        local.control().configure_member_credit(1, 0, terminal).unwrap();
        remote.control().configure_member_credit(0, 1, terminal).unwrap();
        (local, remote)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn retired_quic_credit_stays_charged_until_its_peer_is_fenced() {
        use crate::member_service::tests::pair_with_receive_window;
        use n0_future::time::{Duration, timeout};
        const WINDOW: usize = 4096;
        let (a, b, client, server) = pair_with_receive_window(None).await;
        let (c, d, next_client, next_server) = pair_with_receive_window(None).await;
        let (mut old, incoming) = credit_carrier(&client, &server, false).await;
        let (mut next, mut next_incoming) = credit_carrier(&next_client, &next_server, false).await;
        let budget = ChannelBudget::new(crate::forwarding::ChannelPolicy {
            channel_bytes: WINDOW, node_bytes_per_direction: WINDOW, ..Default::default()
        }).unwrap();
        let mut old_lease = ReceiveLease::new(&budget, incoming.control(), 1, ChannelClass::File);
        let mut next_lease = ReceiveLease::new(&budget, next_incoming.control(), 1, ChannelClass::Forwarding);
        let state = State::default();
        for stream in [&mut old, &mut next] {
            assert!(futures_util::poll!(std::pin::pin!(stream.streams().0.write(b"x"))).is_pending());
        }
        let deadline = Duration::from_secs(3);
        timeout(deadline, async {
            while [incoming.control(), next_incoming.control()].iter().any(|ctl|
                ctl.member_receive_credit().unwrap().requested < 2) {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        old_lease.refresh(&state, &mut budget.usage.lock().unwrap());
        assert_eq!(budget.status()["file_receive_reserved_bytes"], WINDOW);
        // No driver can run between STOP and the second connection's attempt.
        // The authorized peer might still use its grant during precisely this gap.
        incoming.control().abort(crate::channel_stream::REPLACE_CARRIER.into());
        drop(old_lease);
        next_lease.refresh(&state, &mut budget.usage.lock().unwrap());
        assert_eq!(budget.status()["file_receive_reserved_bytes"], WINDOW);
        assert_eq!(budget.status()["forwarding_receive_reserved_bytes"], 0);
        timeout(deadline, async {
            let _ = old.streams().0.stopped().await;
            old.control().abort(crate::channel_stream::REPLACE_CARRIER.into());
            while budget.status()["file_receive_reserved_bytes"] != 0 { tokio::task::yield_now().await; }
            next_lease.refresh(&state, &mut budget.usage.lock().unwrap());
            next.streams().0.write_all(b"x").await.unwrap();
            let mut observed = [0];
            next_incoming.streams().1.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed, *b"x");
        }).await.unwrap();
        assert_eq!(budget.status()["peak_receive_reserved_bytes"], WINDOW);
        drop(next_lease);
        tokio::join!(a.close(), b.close(), c.close(), d.close());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn cancelled_terminal_demand_returns_class_credit_while_its_sibling_stays_open() {
        use crate::member_service::tests::pair_with_receive_window;
        use n0_future::time::{Duration, timeout};
        let (a, b, client, server) = pair_with_receive_window(None).await;
        let (c, d, next_client, next_server) = pair_with_receive_window(None).await;
        let (mut large, remote_large) = credit_carrier(&client, &server, true).await;
        let (mut idle, mut remote_idle) = credit_carrier(&client, &server, true).await;
        let (mut next, mut remote_next) = credit_carrier(&next_client, &next_server, true).await;
        let budget = ChannelBudget::new(crate::forwarding::ChannelPolicy {
            channel_bytes: 8192, node_bytes_per_direction: 8192, ..Default::default()
        }).unwrap();
        // A real ordinary stream already owns the entire base pool. Do not
        // poll its sender after its request until both terminal checks finish.
        let (mut ordinary, remote_ordinary) = credit_carrier(&client, &server, false).await;
        let mut held = ReceiveLease::new(&budget, remote_ordinary.control(), 1, ChannelClass::Forwarding);
        let deadline = Duration::from_secs(3);
        assert!(futures_util::poll!(std::pin::pin!(ordinary.streams().0.write(&[0x52; 8192]))).is_pending());
        timeout(deadline, async {
            while remote_ordinary.control().member_receive_credit().unwrap().requested != 8193 {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        held.refresh(&State::default(), &mut budget.usage.lock().unwrap());
        assert_eq!(budget.status()["forwarding_receive_reserved_bytes"], 8192);
        let regs: Vec<_> = [&remote_large, &remote_idle, &remote_next].into_iter()
            .map(|s| TerminalReceive::register(&budget, s.control(), 1, 0)).collect();
        for lease in &regs { lease.extend_stream_limit(&State::default()); }
        let pending = [0x33; 8192];
        let ctl = remote_large.control();
        timeout(deadline, async {
            loop {
                // Leave the actual QUIC writer parked at its first class grant.
                assert!(futures_util::poll!(std::pin::pin!(large.streams().0.write(&pending))).is_pending());
                tokio::task::yield_now().await;
                if ctl.member_terminal_credit().requested == 8192 { break; }
            }
            while ctl.member_terminal_credit().granted != 4096 { tokio::task::yield_now().await; }
            assert_eq!(ctl.member_terminal_credit().arrived, 0);
            large.control().abort(crate::channel_stream::END_CHANNEL.into());
            while ctl.member_terminal_credit().settled_epochs == 0 { tokio::task::yield_now().await; }
            assert_eq!(ctl.member_terminal_credit().requested, 0);
            assert_eq!(ctl.member_terminal_credit().granted, 0);
            next.streams().0.write_all(b"new").await.unwrap();
            let mut observed = [0; 3];
            remote_next.streams().1.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed, *b"new");
            idle.streams().0.write_all(b"old").await.unwrap();
            remote_idle.streams().1.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed, *b"old");
        }).await.unwrap();
        assert!(budget.status()["peak_receive_reserved_bytes"].as_u64().unwrap() <= 8192 + 4096);
        drop(regs);
        tokio::join!(a.close(), b.close(), c.close(), d.close());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn file_open_credit_spends_the_shared_window_once_and_falls_back_to_need() {
        use crate::member_service::tests::pair_with_receive_window;
        use n0_future::time::{Duration, timeout};

        let (a, b, client, server) = pair_with_receive_window(None).await;
        let (mut first, mut incoming) = credit_carrier(&client, &server, false).await;
        let (mut later, mut other_incoming) = credit_carrier(&client, &server, false).await;
        let budget = ChannelBudget::new(crate::forwarding::ChannelPolicy {
            channel_bytes: CHUNK_BYTES,
            node_bytes_per_direction: CHUNK_BYTES,
            ..Default::default()
        })
        .unwrap();
        let state = State::default();
        let control = incoming.control();
        let mut lease = ReceiveLease::new(&budget, control.clone(), 1, ChannelClass::File);
        lease.refresh(&state, &mut budget.usage.lock().unwrap());
        assert_eq!(control.member_receive_credit().unwrap().granted, 1);
        assert_eq!(budget.status()["receive_reserved_bytes"], 0);

        lease.first_file_window = true;
        lease.refresh(&state, &mut budget.usage.lock().unwrap());
        let opening = control.member_receive_credit().unwrap();
        assert_eq!(opening.requested, 0);
        assert_eq!(
            opening.granted,
            1 + CHUNK_BYTES as u64,
            "authorized FileChannel opening should grant its first window without a NEED"
        );
        assert_eq!(budget.status()["file_receive_reserved_bytes"], CHUNK_BYTES);

        let other_control = other_incoming.control();
        let mut other = ReceiveLease::new(&budget, other_control.clone(), 1, ChannelClass::File);
        other.first_file_window = true;
        other.refresh(&state, &mut budget.usage.lock().unwrap());
        assert_eq!(other_control.member_receive_credit().unwrap().granted, 1);
        assert_eq!(budget.status()["receive_reserved_bytes"], CHUNK_BYTES);

        timeout(Duration::from_secs(3), async {
            first.streams().0.write_all(b"open").await.unwrap();
            let mut observed = [0; 4];
            incoming
                .streams()
                .1
                .read_exact(&mut observed)
                .await
                .unwrap();
            assert_eq!(&observed, b"open");
            control.abort(END_CHANNEL.into());
            drop(lease);
            let _ = first.streams().0.stopped().await;
            first.control().abort(END_CHANNEL.into());
            while budget.status()["receive_reserved_bytes"] != 0 {
                tokio::task::yield_now().await;
            }
            // No second unsolicited grant when shared capacity returns. The
            // first real need can now use that same capacity as before.
            other.refresh(&state, &mut budget.usage.lock().unwrap());
            assert_eq!(other_control.member_receive_credit().unwrap().granted, 1);
            let mut write = std::pin::pin!(later.streams().0.write_all(b"next"));
            assert!(futures_util::poll!(write.as_mut()).is_pending());
            while other_control.member_receive_credit().unwrap().requested < 5 {
                tokio::task::yield_now().await;
            }
            other.refresh(&state, &mut budget.usage.lock().unwrap());
            write.await.unwrap();
            other_incoming
                .streams()
                .1
                .read_exact(&mut observed)
                .await
                .unwrap();
            assert_eq!(&observed, b"next");
        })
        .await
        .unwrap();
        other_control.abort(END_CHANNEL.into());
        drop(other);
        tokio::join!(a.close(), b.close());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn delivered_file_records_grow_and_refill_quic_credit_without_fresh_need() {
        use crate::member_service::tests::pair_with_receive_window;
        use n0_future::time::{Duration, timeout};
        use tokio::io::AsyncReadExt;

        struct LivePeer<'a>(&'a iroh::endpoint::MemberConnection);
        impl ChannelTransport for LivePeer<'_> {
            fn network_interrupted(&self) -> bool {
                self.0.close_reason().is_some()
            }
        }

        let (a, b, client, server) = pair_with_receive_window(None).await;
        let (mut outgoing, mut incoming) = credit_carrier(&client, &server, false).await;
        let control = incoming.control();
        let budget = ChannelBudget::new(Default::default()).unwrap();
        let channel = BusinessChannel::new(budget.clone(), ChannelClass::File);
        let mut lease = Some(ReceiveLease::new(
            &budget,
            control.clone(),
            1,
            ChannelClass::File,
        ));
        let limit = channel.channel_bytes() as u64;
        let record_bytes = CHUNK_BYTES as u64;
        let record = vec![0x5d; CHUNK_BYTES];
        let (mut write, mut read) = tokio::io::duplex(CHUNK_BYTES);
        let transport = LivePeer(&server);
        let wait_for_credit = async |offset| {
            timeout(Duration::from_secs(1), async {
                loop {
                    let credit = control.member_receive_credit().unwrap();
                    if credit.granted >= offset {
                        break credit;
                    }
                    n0_future::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
        };
        // Observe two actual NEEDs before downloading the first record. The
        // second arrives while the first grant is still charged at this end.
        for step in 1..=2 {
            let send = outgoing.streams().0;
            let mut sending = std::pin::pin!(send.write_all(&record));
            assert!(futures_util::poll!(sending.as_mut()).is_pending());
            let end = 1 + step * record_bytes;
            timeout(Duration::from_secs(1), async {
                while control.member_receive_credit().unwrap().requested < end {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the peer requests one file record");
            lease.as_mut().unwrap().refresh(
                &channel.state.lock().unwrap(),
                &mut budget.usage.lock().unwrap(),
            );
            assert_eq!(control.member_receive_credit().unwrap().granted, end);
            if step == 1 {
                timeout(Duration::from_secs(1), sending)
                    .await
                    .expect("the first grant reaches the sender")
                    .unwrap();
            }
        }
        let exchange = async {
            let send = outgoing.streams().0;
            let mut observed = vec![0; CHUNK_BYTES];
            read.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed, record);
            // Exactly one record was delivered, leaving the other earlier
            // grant intact. It must not hide this real consumption from the
            // growing file window or require a third NEED to grow it.
            let grown = wait_for_credit(1 + 2 * record_bytes + record_bytes / 2)
                .await
                .expect("delivery must advance the file window despite the queued second NEED");
            assert_eq!(grown.requested, 1 + 2 * record_bytes);
            let mut offset = 1 + record_bytes;
            let before = loop {
                send.write_all(&record).await.unwrap();
                read.read_exact(&mut observed).await.unwrap();
                assert_eq!(observed, record);
                offset += record_bytes;
                let credit = control.member_receive_credit().unwrap();
                if credit.granted.saturating_sub(offset) >= limit - record_bytes {
                    break credit;
                }
            };
            // There is still almost a full window (no sender NEED). The next
            // delivered record must be made available to a future write.
            send.write_all(&record).await.unwrap();
            read.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed, record);
            let after = wait_for_credit(before.granted + record_bytes)
                .await
                .expect("a delivered record must refill a warm file window without fresh demand");
            assert_eq!(after.requested, before.requested);
            assert!(
                budget.status()["peak_receive_reserved_bytes"]
                    .as_u64()
                    .unwrap()
                    <= limit
            );
        };
        tokio::select! {
            result = timeout(Duration::from_secs(5), exchange) => result.expect("establish a warm file window"),
            _ = channel.download(incoming.streams().1, &mut lease, None, &transport) => panic!("the live receive stream ended unexpectedly"),
            result = channel.deliver(&mut write, false) => panic!("the file reader ended unexpectedly: {result:?}"),
        }
        control.abort(crate::channel_stream::END_CHANNEL.into());
        drop(lease);
        tokio::join!(a.close(), b.close());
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

    #[tokio::test]
    async fn unconfirmed_file_tails_share_the_base_pool_without_using_the_terminal_reserve() {
        let budget = ChannelBudget::new(Default::default()).unwrap();
        let first = BusinessChannel::new(budget.clone(), ChannelClass::File);
        let second = BusinessChannel::new(budget.clone(), ChannelClass::File);
        let terminal = BusinessChannel::new(budget.clone(), ChannelClass::Terminal);
        let payload = vec![0x42; 1280 * 1024 + 1];
        for (channel, expected) in [(&first, 1280 * 1024), (&second, 768 * 1024), (&terminal, 4096)] {
            let mut input = payload.as_slice();
            let read = std::pin::pin!(channel.read_local(&mut input));
            assert!(futures_util::poll!(read).is_pending());
            assert_eq!(channel.unconfirmed_bytes(), expected);
        }
        assert_eq!(budget.status()["file_send_bytes"], 2 * 1024 * 1024);
        assert_eq!(budget.status()["terminal_send_bytes"], 4096);

        let small = ChannelBudget::new(crate::forwarding::ChannelPolicy {
            channel_bytes: 64 * 1024,
            node_bytes_per_direction: 96 * 1024,
            ..Default::default()
        }).unwrap();
        assert_eq!(small.status()["file_channel_bytes_per_direction"], 96 * 1024);
        assert_eq!(small.channel_bytes(ChannelClass::Forwarding), 64 * 1024);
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
}

impl BusinessChannel {
    pub(crate) fn new(budget: Arc<ChannelBudget>, class: ChannelClass) -> Self {
        Self {
            state: Mutex::new(State::default()),
            budget,
            class,
            response_mode: TcpMode::Stream,
            prime_file_transfer: false,
            #[cfg(feature = "nat-lab-test-hooks")]
            hooks: Default::default(),
        }
    }
    pub(crate) fn file_transfer(budget: Arc<ChannelBudget>) -> Self {
        let mut channel = Self::new(budget, ChannelClass::File);
        channel.prime_file_transfer = true;
        channel
    }

    pub(crate) fn tcp_responder(budget: Arc<ChannelBudget>, mode: TcpMode) -> Self {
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
                    let available = self.channel_bytes().saturating_sub((state.end() - state.remote_delivered) as usize)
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

    pub(crate) fn channel_bytes(&self) -> usize {
        self.budget.channel_bytes(self.class)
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
        let data = &stream.fence.data;
        let terminal_receive = data.is_member_terminal().then(|| {
            TerminalReceive::register(
                &self.budget,
                data.clone(),
                data_recv.bytes_read().unwrap_or_default(),
                self.state.lock().unwrap().progress.accepted,
            )
        });
        let mut receive_lease = data.member_receive_credit().map(|_| {
            let mut lease = ReceiveLease::new(
                &self.budget,
                data.clone(),
                data_recv.bytes_read().unwrap_or_default(),
                self.class,
            );
            // File owners reach carry after authorizing the pair and writing
            // or reading Ready. A reconnect must not repeat this initial grant.
            lease.first_file_window = self.prime_file_transfer && !stream.attempt.resume;
            lease
        });
        // Drop the fence before refunding promises on task cancellation.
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
                        self.upload(&mut data_send, terminal_receive.as_ref(), transport),
                        self.download(&mut data_recv, &mut receive_lease, terminal_receive.as_ref(), transport),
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
        terminal_receive: Option<&TerminalReceive<'_>>,
        transport: &impl ChannelTransport,
    ) -> Result<(), ChannelError> {
        let mut updates = self.budget.changed.subscribe();
        let (mut cursor, fin_acknowledged) = {
            let state = self.state.lock().unwrap();
            (state.acknowledged, state.fin_acknowledged)
        };
        if fin_acknowledged {
            // Reconciliation proved the peer already took this direction's
            // FIN. Retire only the unused send half; Drop would issue a FIN.
            let _ = send.reset(0u32.into());
            return Ok(());
        }
        let mut bytes = Vec::new();
        loop {
            updates.borrow_and_update();
            let finish = {
                let state = self.state.lock().unwrap();
                let count = (state.end() - cursor).min(CHUNK_BYTES as u64) as usize;
                bytes.clear();
                bytes.extend(
                    state
                        .pending
                        .iter()
                        .skip((cursor - state.acknowledged) as usize)
                        .take(count),
                );
                state.local_fin && count == 0
            };
            if !bytes.is_empty() {
                if let Some(terminal) = terminal_receive {
                    terminal.expect_reply();
                }
                let count = send
                    .write(&bytes)
                    .await
                    .map_err(|error| carrier_error(transport, error.into()))?;
                cursor += count as u64;
            } else if finish {
                send.finish()
                    .map_err(|error| carrier_error(transport, error.into()))?;
                return Ok(());
            } else {
                let _ = updates.changed().await;
            }
        }
    }

    async fn download(
        &self,
        recv: &mut iroh::endpoint::RecvStream,
        lease: &mut Option<ReceiveLease<'_>>,
        terminal: Option<&TerminalReceive<'_>>,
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
                    let available = if let Some(terminal) = terminal {
                        terminal.extend_stream_limit(&state);
                        // The class and stream ceilings already gate data at
                        // ingress; one byte also lets a full stream see FIN.
                        (self.channel_bytes() - state.received.len()).max(1)
                    } else if let Some(lease) = lease.as_mut() {
                        lease.refresh(&state, &mut usage);
                        // With no granted payload, a one-byte poll can only
                        // observe FIN/reset or Pending; it cannot ingest data.
                        lease.unaccepted().max(1)
                    } else {
                        (self.channel_bytes() - state.received.len()).min(
                            self.class.available(
                                usage.receive + usage.receive_promised,
                                usage.terminal_receive + usage.terminal_receive_promised,
                                self.budget.policy.node_bytes_per_direction,
                            ),
                        )
                    }.min(bytes.len());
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
                            if let Some(terminal) = terminal {
                                terminal.accept(count, &mut usage);
                            } else if let Some(lease) = lease.as_mut() {
                                lease.accept(count, &mut usage);
                            }
                            state.received.extend(buffer.filled());
                            state.progress.accepted += count as u64;
                            state.progress.fin = count == 0;
                            usage.receive += count;
                            usage.terminal_receive += self.class.terminal_bytes(count);
                            usage.file_receive += self.class.file_bytes(count);
                            usage.peak_receive = usage.peak_receive.max(usage.receive);
                            usage.peak_receive_reserved = usage.peak_receive_reserved.max(
                                usage.receive + usage.receive_promised
                            );
                            Poll::Ready(Ok(count))
                        }
                    }
                }) => result.map_err(|error| carrier_error(transport, error))?,
                _ = updates.changed() => continue,
            };
            self.budget.notify();
            if count == 0 {
                lease.take();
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

//! Continuous dual-mode throughput measurements on an authenticated member session:
//! - Real paired `BusinessChannel` (`Channel1` / `Channel4`), surviving path upgrades/fallbacks
//! - Ephemeral OS `TcpStream` physical baseline (`RawTcp1` / `RawTcp4`)

pub use miocube_types::links::LinkThroughputMode;

use std::{
    collections::BTreeMap,
    future::Future,
    io,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{FutureExt, StreamExt, future::try_join_all, stream::FuturesUnordered};
use iroh::{
    EndpointAddr, EndpointId, TransportAddr,
    endpoint::{
        LocalTransportAddr, MemberConnection, MemberStream, Path, PathEvent, PathEventStream,
        PathStats, RecvStream, SendStream, StreamControl,
    },
};
use miocube_types::host_ipc::{ThroughputObservation, ThroughputProvenance};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::{
    business_channel::{
        BusinessChannel, ChannelClass, ChannelContext, ChannelError, ChannelTransport,
    },
    channel_stream::ChannelStream,
    connection_coordinator::connection_diagnostic::emit_link,
    forwarding::{ChannelReady, ChannelRequest},
    native_client::{NativeClient, NativeClientRuntime},
    native_member_links::{
        MemberPathQuality, bound_transport_detail, observe_transport, path_detail, path_local_ip,
        path_stats_detail,
    },
    native_member_services::{MemberService, ServiceTransport},
    native_network::member_fusion_attempt_id,
    path_selection::MemberPathKind,
    resources::ResourceEndpoint,
};

/// Safety cap for continuous throughput runs (5 minutes) so a forgotten run
/// cannot saturate a link indefinitely.
pub const LINK_THROUGHPUT_SAFETY_CAP: Duration = Duration::from_secs(300);

const MAX_DURATION_MS: u32 = 300_000;
const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const MIN_SAMPLE_INTERVAL_MS: u32 = 50;
const MAX_SAMPLE_INTERVAL_MS: u32 = 5_000;
const GRACE: Duration = Duration::from_secs(10);
const SETUP: Duration = Duration::from_secs(5);
const DRAIN_STOP_GRACE: Duration = Duration::from_millis(120);
const MAX_CONTROL_MSG: usize = 4096;
const CHUNK: Bytes = Bytes::from_static(&[0; 256 * 1024]);
const MAX_IPS: usize = 8;
const RAW_TCP_READY: u8 = 1;
const RAW_TCP_COMMIT: u8 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkThroughputFailure {
    Busy,
    NotConnected,
    TcpUnreachable,
    PeerUnavailable,
    TimedOut,
}

impl LinkThroughputFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::NotConnected => "not-connected",
            Self::TcpUnreachable => "tcp-unreachable",
            Self::PeerUnavailable => "peer-unavailable",
            Self::TimedOut => "timed-out",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkThroughputStopReason {
    ManualStop,
    SafetyCapReached,
    Completed,
    Failed,
}

impl LinkThroughputStopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManualStop => "manual-stop",
            Self::SafetyCapReached => "safety-cap",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkThroughputSample {
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub elapsed_ms: u64,
    pub interval_ms: u64,
    pub interval_bytes: u64,
    pub total_bytes: u64,
    /// Instantaneous decimal MB/s over the latest sampling interval.
    pub mb_per_sec: f64,
    /// Instantaneous decimal Mb/s over the latest sampling interval.
    pub mbps: f64,
    /// Cumulative average decimal MB/s since run start.
    pub avg_mb_per_sec: f64,
    /// Cumulative average decimal Mb/s since run start.
    pub avg_mbps: f64,
    pub observation: ThroughputObservation,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkThroughputResult {
    pub provenance: ThroughputProvenance,
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub observation: Option<ThroughputObservation>,
    pub stop_reason: LinkThroughputStopReason,
    pub failure: Option<LinkThroughputFailure>,
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ControlRequest {
    mode: LinkThroughputMode,
    max_duration_ms: u32,
    sample_interval_ms: u32,
}

impl ControlRequest {
    fn validate(&self) -> io::Result<()> {
        if !(1..=MAX_DURATION_MS).contains(&self.max_duration_ms)
            || !(MIN_SAMPLE_INTERVAL_MS..=MAX_SAMPLE_INTERVAL_MS).contains(&self.sample_interval_ms)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn max_duration(self) -> Duration {
        Duration::from_millis(u64::from(self.max_duration_ms))
    }

    fn sample_interval(self) -> Duration {
        Duration::from_millis(u64::from(self.sample_interval_ms))
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ControlReply {
    ChannelReady {
        token: [u8; 16],
    },
    TcpOffer {
        port: u16,
        token: [u8; 16],
        local_direct_ips: Vec<IpAddr>,
    },
    Busy,
    TcpUnavailable,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ControlCommand {
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ControlEvent {
    Tick {
        received_bytes: u64,
        elapsed_ms: u64,
    },
    Summary {
        received_bytes: u64,
        elapsed_ms: u64,
    },
}

fn valid_final_sample(summary: (u64, u64), previous: (u64, u64)) -> bool {
    let (bytes, elapsed_ms) = summary;
    bytes >= previous.0 && elapsed_ms >= previous.1 && (bytes == 0 || elapsed_ms > 0)
}

#[derive(Serialize, Deserialize)]
struct ThroughputChannelOpen {
    #[serde(flatten)]
    request: ChannelRequest,
    token: [u8; 16],
    index: u8,
}

async fn write_msg<T: Serialize>(send: &mut SendStream, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if bytes.len() > MAX_CONTROL_MSG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "throughput control message exceeds limit",
        ));
    }
    let len = u16::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidData)?;
    send.write_all(&len.to_be_bytes())
        .await
        .map_err(io::Error::other)?;
    send.write_all(&bytes).await.map_err(io::Error::other)?;
    Ok(())
}

/// Cancel-safe length-prefixed JSON control message reader.
/// Safe to use directly inside `tokio::select!`: if another branch resolves
/// while a header or payload is partially read, already-consumed bytes remain
/// buffered in `self` and resume cleanly on the next call.
struct MsgReader {
    header: [u8; 2],
    header_read: usize,
    body: Vec<u8>,
    body_read: usize,
}

impl MsgReader {
    fn new() -> Self {
        Self {
            header: [0; 2],
            header_read: 0,
            body: Vec::new(),
            body_read: 0,
        }
    }

    async fn read<T: DeserializeOwned>(&mut self, recv: &mut RecvStream) -> io::Result<T> {
        while self.header_read < 2 {
            let n = recv
                .read(&mut self.header[self.header_read..])
                .await
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.header_read += n;
        }
        let len = u16::from_be_bytes(self.header) as usize;
        if len == 0 || len > MAX_CONTROL_MSG {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.body.len() != len {
            self.body.resize(len, 0);
        }
        while self.body_read < len {
            let n = recv
                .read(&mut self.body[self.body_read..len])
                .await
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.body_read += n;
        }
        let decoded = serde_json::from_slice(&self.body[..len])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
        self.header_read = 0;
        self.body_read = 0;
        self.body.clear();
        decoded
    }
}

/// Ensures spawned throughput sender workers never outlive the outer probe
/// future: dropping `SenderGuard` cancels the stop token and aborts every
/// remaining worker task immediately.
struct SenderGuard {
    stop: CancellationToken,
    tasks: tokio::task::JoinSet<Result<(), String>>,
}

impl SenderGuard {
    fn new(stop: CancellationToken) -> Self {
        Self {
            stop,
            tasks: tokio::task::JoinSet::new(),
        }
    }

    fn spawn<F>(&mut self, future: F)
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.tasks.spawn(future);
    }

    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    async fn join_next(&mut self) -> Option<Result<Result<(), String>, tokio::task::JoinError>> {
        self.tasks.join_next().await
    }

    async fn stop_and_drain(&mut self) -> Result<(), String> {
        self.stop.cancel();
        if self.tasks.is_empty() {
            return Ok(());
        }
        let mut first_error: Option<String> = None;
        let mut record = |result: Result<Result<(), String>, tokio::task::JoinError>| match result {
            Ok(Ok(())) => {}
            Ok(Err(detail)) if first_error.is_none() => first_error = Some(detail),
            Err(join_err) if !join_err.is_cancelled() && first_error.is_none() => {
                first_error = Some(format!("测速发送任务异常终止：{join_err}"));
            }
            _ => {}
        };
        let _ = timeout(DRAIN_STOP_GRACE, async {
            while let Some(result) = self.tasks.join_next().await {
                record(result);
            }
        })
        .await;
        self.tasks.abort_all();
        while let Some(result) = self.tasks.join_next().await {
            record(result);
        }
        first_error.map_or(Ok(()), Err)
    }

    fn abort_all(&mut self) {
        self.stop.cancel();
        self.tasks.abort_all();
    }
}

impl Drop for SenderGuard {
    fn drop(&mut self) {
        self.abort_all();
    }
}

struct AbortTaskOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortTaskOnDrop {
    async fn finish_with_grace(&mut self) {
        if let Some(handle) = self.0.take() {
            let abort = handle.abort_handle();
            if timeout(DRAIN_STOP_GRACE, handle).await.is_err() {
                abort.abort();
            }
        }
    }

    fn abort(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        self.abort();
    }
}

struct ReceiverRun {
    token: [u8; 16],
    streams: u8,
    claimed: AtomicU8,
    received_bytes: AtomicU64,
    first_byte_us: AtomicU64,
    last_elapsed_ms: AtomicU64,
    created: Instant,
    open_streams: AtomicUsize,
    streams_done: Notify,
    cancel: CancellationToken,
}

impl ReceiverRun {
    fn new(token: [u8; 16], streams: u8) -> Arc<Self> {
        Arc::new(Self {
            token,
            streams,
            claimed: AtomicU8::new(0),
            received_bytes: AtomicU64::new(0),
            first_byte_us: AtomicU64::new(u64::MAX),
            last_elapsed_ms: AtomicU64::new(0),
            created: Instant::now(),
            open_streams: AtomicUsize::new(0),
            streams_done: Notify::new(),
            cancel: CancellationToken::new(),
        })
    }

    fn record_bytes(&self, count: usize) {
        if count == 0 {
            return;
        }
        if self.first_byte_us.load(Ordering::Acquire) == u64::MAX {
            let now_us = self.created.elapsed().as_micros() as u64;
            let _ = self.first_byte_us.compare_exchange(
                u64::MAX,
                now_us,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.received_bytes
            .fetch_add(count as u64, Ordering::Relaxed);
    }

    fn elapsed_ms(&self) -> u64 {
        let start_us = self.first_byte_us.load(Ordering::Acquire);
        let candidate = if start_us != u64::MAX {
            let now_us = self.created.elapsed().as_micros() as u64;
            now_us.saturating_sub(start_us).div_ceil(1000).max(1)
        } else {
            0
        };
        self.last_elapsed_ms
            .fetch_max(candidate, Ordering::AcqRel)
            .max(candidate)
    }

    fn enter_stream(self: &Arc<Self>) -> StreamGuard {
        self.open_streams.fetch_add(1, Ordering::AcqRel);
        StreamGuard(self.clone())
    }
}

struct StreamGuard(Arc<ReceiverRun>);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        if self.0.open_streams.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.streams_done.notify_waiters();
        }
    }
}

enum PeerSlot {
    Outgoing { cancel: CancellationToken },
    Incoming { run: Arc<ReceiverRun> },
}

// Shared across the native runtime, so incoming and outgoing probes cannot
// overlap for one peer even if the member session is replaced.
pub(crate) struct Probes {
    budget: Arc<ChannelContext>,
    active: Mutex<BTreeMap<EndpointId, PeerSlot>>,
}

struct Slot {
    probes: Arc<Probes>,
    peer: EndpointId,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(slot) = self.probes.active.lock().unwrap().remove(&self.peer) {
            match slot {
                PeerSlot::Outgoing { cancel } => cancel.cancel(),
                PeerSlot::Incoming { run } => run.cancel.cancel(),
            }
        }
    }
}

struct PendingStream(Option<StreamControl>);

impl Drop for PendingStream {
    fn drop(&mut self) {
        if let Some(control) = &self.0 {
            control.abort(1u32.into());
        }
    }
}

struct ThroughputCarrier(ServiceTransport);

impl ChannelTransport for ThroughputCarrier {
    fn network_interrupted(&self) -> bool {
        self.0.network_interrupted()
    }

    fn application_stop(&self, code: u64) -> bool {
        self.0.application_stop(code)
    }
}

impl Probes {
    pub(crate) fn new(budget: Arc<ChannelContext>) -> Self {
        Self {
            budget,
            active: Mutex::new(BTreeMap::new()),
        }
    }

    fn claim(self: &Arc<Self>, peer: EndpointId, owner: PeerSlot) -> Option<Slot> {
        use std::collections::btree_map::Entry;
        match self.active.lock().unwrap().entry(peer) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                slot.insert(owner);
                Some(Slot {
                    probes: self.clone(),
                    peer,
                })
            }
        }
    }

    /// Handle the control stream (`MemberService::LinkThroughput`) for both
    /// real paired `BusinessChannel` probes and ephemeral OS `TcpStream` probes.
    pub(crate) async fn serve(
        self: &Arc<Self>,
        connection: &MemberConnection,
        resources: &ResourceEndpoint,
        mut stream: MemberStream,
    ) {
        #[cfg(windows)]
        let _high_res_timer = crate::desktop_stream::WindowsHighResTimerGuard::acquire();
        let mut pending = PendingStream(Some(stream.control()));
        let (send, recv) = stream.streams();
        let mut reader = MsgReader::new();
        let Ok(Ok(request)) = timeout(SETUP, reader.read::<ControlRequest>(recv)).await else {
            return;
        };
        if request.validate().is_err() {
            return;
        }
        let peer = connection.remote_id();
        let token: [u8; 16] = rand::random();
        let run = ReceiverRun::new(token, request.mode.streams());
        let Some(slot) = self.claim(peer, PeerSlot::Incoming { run: run.clone() }) else {
            let _ = write_msg(send, &ControlReply::Busy).await;
            let _ = send.finish();
            pending.0 = None;
            return;
        };

        let result = timeout(request.max_duration() + GRACE, async {
            let mut tcp_task = AbortTaskOnDrop(if request.mode.is_raw_tcp() {
                let listener = match tcp_listener() {
                    Ok(listener) => listener,
                    Err(_) => {
                        write_msg(send, &ControlReply::TcpUnavailable).await?;
                        return Ok(());
                    }
                };
                let offer = ControlReply::TcpOffer {
                    port: listener.local_addr()?.port(),
                    token,
                    local_direct_ips: local_ips(connection, resources),
                };
                write_msg(send, &offer).await?;
                let run_for_tcp = run.clone();
                let setup_deadline = Instant::now() + SETUP;
                Some(tokio::spawn(async move {
                    let _ = serve_tcp_continuous(listener, run_for_tcp, setup_deadline).await;
                }))
            } else {
                write_msg(send, &ControlReply::ChannelReady { token }).await?;
                None
            });

            let deadline = Instant::now() + request.max_duration();
            let mut ticker = tokio::time::interval(request.sample_interval());
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip the immediate t=0 tick so the first sample fires after one interval.
            ticker.tick().await;

            loop {
                tokio::select! {
                    biased;
                    cmd = reader.read::<ControlCommand>(recv) => {
                        match cmd {
                            Ok(ControlCommand::Stop) => break,
                            Err(_) => {
                                run.cancel.cancel();
                                tcp_task.abort();
                                return Ok(());
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => break,
                    _ = ticker.tick() => {
                        let event = ControlEvent::Tick {
                            received_bytes: run.received_bytes.load(Ordering::Relaxed),
                            elapsed_ms: run.elapsed_ms(),
                        };
                        if write_msg(send, &event).await.is_err() {
                            run.cancel.cancel();
                            tcp_task.abort();
                            return Ok(());
                        }
                    }
                }
            }

            // Wait briefly for in-flight sender FIN drains so the final byte
            // count captures data already flushed before Stop.
            if run.open_streams.load(Ordering::Acquire) > 0 {
                let notified = run.streams_done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if run.open_streams.load(Ordering::Acquire) > 0 {
                    let _ = timeout(DRAIN_STOP_GRACE, notified).await;
                }
            }
            run.cancel.cancel();
            tcp_task.finish_with_grace().await;
            let summary = ControlEvent::Summary {
                received_bytes: run.received_bytes.load(Ordering::Relaxed),
                elapsed_ms: run.elapsed_ms(),
            };
            let _ = write_msg(send, &summary).await;
            Ok::<_, io::Error>(())
        })
        .await;

        drop(slot);
        if let Ok(Ok(())) = result
            && send.finish().is_ok()
        {
            pending.0 = None;
        }
    }

    /// Handle a real paired `BusinessChannel` (`MemberService::LinkThroughputChannel`)
    /// data stream opened by an active `Channel1` / `Channel4` throughput probe.
    pub(crate) async fn serve_channel(&self, transport: ServiceTransport) {
        let peer = transport.remote_id();
        let Ok(Some(mut pair)) = transport.take_channel() else {
            return;
        };
        let Ok(Ok(open)) =
            timeout(SETUP, pair.control.read_control::<ThroughputChannelOpen>()).await
        else {
            return;
        };
        if pair.attempt.matches(&open.request).is_err() {
            let _ = pair.finish_open(ChannelReady::Rejected).await;
            return;
        }
        let run = {
            let active = self.active.lock().unwrap();
            match active.get(&peer) {
                Some(PeerSlot::Incoming { run }) => Some(run.clone()),
                _ => None,
            }
        };
        let Some(run) = run else {
            let _ = pair.finish_open(ChannelReady::Rejected).await;
            return;
        };
        if open.token != run.token
            || open.index >= run.streams
            || run.claimed.fetch_or(1 << open.index, Ordering::AcqRel) & (1 << open.index) != 0
        {
            let _ = pair.finish_open(ChannelReady::Rejected).await;
            return;
        }

        let _stream_guard = run.enter_stream();
        let channel = Arc::new(BusinessChannel::new(
            self.budget.clone(),
            ChannelClass::Throughput,
        ));
        let (_writer, mut reader) = BusinessChannel::direct_io(channel.clone());
        let carrier = ThroughputCarrier(transport);
        let cancel_drive = run.cancel.clone();
        let drive = async {
            let network = async {
                match channel
                    .accept_carrier(pair, &carrier, async { Ok(()) })
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(ChannelError::Business(error)) => Err(error.into()),
                    Err(ChannelError::RecoveryExpired) | Err(ChannelError::NetworkInterrupted) => {
                        Err(io::Error::from(io::ErrorKind::ConnectionAborted).into())
                    }
                }
            };
            tokio::select! {
                biased;
                _ = cancel_drive.cancelled() => {}
                _ = channel.run_direct(network) => {}
            }
        };
        let drain = async {
            loop {
                let count = tokio::select! {
                    biased;
                    _ = run.cancel.cancelled() => break,
                    res = reader.discard_ready(CHUNK.len()) => match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    }
                };
                run.record_bytes(count);
                tokio::task::consume_budget().await;
            }
        };
        let _ = tokio::join!(drive, drain);
    }
}

struct SeenPath {
    kind: MemberPathKind,
    transport: serde_json::Value,
    start: PathStats,
    last: PathStats,
    peak_consecutive_pto: u32,
    present: bool,
}

impl SeenPath {
    fn new(kind: MemberPathKind, transport: serde_json::Value) -> Self {
        Self {
            kind,
            transport,
            // A path born during the run contributes all its datagrams.
            start: PathStats::default(),
            last: PathStats::default(),
            peak_consecutive_pto: 0,
            present: false,
        }
    }

    fn update(&mut self, stats: PathStats) {
        self.last = stats;
        self.peak_consecutive_pto = self
            .peak_consecutive_pto
            .max(Path::sample_stats(&stats).pto_count);
    }

    fn deltas(&self) -> Option<(u64, u64)> {
        let start = Path::sample_stats(&self.start);
        let end = Path::sample_stats(&self.last);
        Some((
            end.measured_lost_packets?
                .saturating_sub(start.lost_packets),
            end.raw_congestion_events
                .saturating_sub(start.raw_congestion_events),
        ))
    }
}

struct PathTracker {
    connection: MemberConnection,
    events: PathEventStream,
    session_id: Option<String>,
    start_selected_path_id: Option<String>,
    selected_path_id: Option<String>,
    last_selected_path_id: Option<String>,
    seen_paths: BTreeMap<String, SeenPath>,
    start_paths_json: Vec<serde_json::Value>,
    path_switches: u32,
}

impl PathTracker {
    fn capture(
        connection: &MemberConnection,
        classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
        interfaces: &iroh::address_scope::InterfaceState,
    ) -> Self {
        let mut tracker = Self {
            connection: connection.clone(),
            events: connection.path_events(),
            session_id: member_fusion_attempt_id(connection).ok().map(hex::encode),
            start_selected_path_id: None,
            selected_path_id: None,
            last_selected_path_id: None,
            seen_paths: BTreeMap::new(),
            start_paths_json: Vec::new(),
            path_switches: 0,
        };
        tracker.observe(classify, interfaces);
        for seen in tracker.seen_paths.values_mut() {
            seen.start = seen.last;
        }
        tracker
            .start_selected_path_id
            .clone_from(&tracker.selected_path_id);
        tracker.start_paths_json = tracker.paths_json();
        tracker
    }

    fn paths_json(&self) -> Vec<serde_json::Value> {
        self.seen_paths
            .iter()
            .filter(|(_, seen)| seen.present)
            .map(|(id, seen)| {
                path_detail(
                    id,
                    seen.kind,
                    self.selected_path_id.as_ref() == Some(id),
                    &seen.transport,
                    path_stats_detail(seen.last),
                )
            })
            .collect()
    }

    fn select(&mut self, id: String) {
        if self
            .last_selected_path_id
            .as_ref()
            .is_some_and(|last| last != &id)
        {
            self.path_switches = self.path_switches.saturating_add(1);
        }
        self.last_selected_path_id = Some(id);
    }

    fn record(
        &mut self,
        id: String,
        kind: MemberPathKind,
        remote: &TransportAddr,
        local: &LocalTransportAddr,
        interfaces: &iroh::address_scope::InterfaceState,
        stats: PathStats,
    ) -> &mut SeenPath {
        use std::collections::btree_map::Entry;

        // A binding can change under the same path ID. Retain the counters,
        // but report the latest binding, including the final one on close.
        let transport = bound_transport_detail(remote, local, interfaces);
        let seen = match self.seen_paths.entry(id) {
            Entry::Vacant(entry) => entry.insert(SeenPath::new(kind, transport)),
            Entry::Occupied(entry) => {
                let seen = entry.into_mut();
                seen.kind = kind;
                seen.transport = transport;
                seen
            }
        };
        seen.update(stats);
        seen
    }

    fn record_event(
        &mut self,
        event: PathEvent,
        classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
        interfaces: &iroh::address_scope::InterfaceState,
    ) {
        match event {
            PathEvent::Selected { id, .. } => self.select(id.to_string()),
            PathEvent::Closed {
                id,
                remote_addr,
                local_addr,
                last_stats,
                ..
            } => {
                if let Some(kind) = classify(&remote_addr) {
                    self.record(
                        id.to_string(),
                        kind,
                        &remote_addr,
                        &local_addr,
                        interfaces,
                        *last_stats,
                    );
                }
            }
            // Reconcile open paths and the current selection on the next snapshot.
            _ => {}
        }
    }

    fn observe(
        &mut self,
        classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
        interfaces: &iroh::address_scope::InterfaceState,
    ) -> ThroughputObservation {
        // Include events queued during setup or while draining the senders.
        while let Some(Some(event)) = self.events.next().now_or_never() {
            self.record_event(event, classify, interfaces);
        }
        for seen in self.seen_paths.values_mut() {
            seen.present = false;
        }
        let connection = self.connection.clone();
        let paths = connection.paths();
        self.selected_path_id = None;
        let mut path_kind = None;
        let mut rtt_us = None;
        let mut current_consecutive_pto = None;
        for path in paths.iter() {
            let id = path.id().to_string();
            let kind = classify(path.remote_addr());
            let stats = path.stats();
            if path.is_selected() {
                self.select(id.clone());
                self.selected_path_id = Some(id.clone());
                path_kind = kind;
                rtt_us = MemberPathQuality::from(stats).rtt_us;
                current_consecutive_pto = Some(Path::sample_stats(&stats).pto_count);
            }
            if let Some(kind) = kind {
                self.record(
                    id,
                    kind,
                    path.remote_addr(),
                    path.local_addr(),
                    interfaces,
                    stats,
                )
                .present = true;
            }
        }
        let deltas = self
            .seen_paths
            .values()
            .filter_map(SeenPath::deltas)
            .reduce(|(loss, congestion), (l, c)| {
                (loss.saturating_add(l), congestion.saturating_add(c))
            });
        let (lost_packets_delta, congestion_events_delta) = deltas.unzip();
        ThroughputObservation::MemberChannel {
            path_kind,
            rtt_us,
            lost_packets_delta,
            congestion_events_delta,
            path_switches: self.path_switches,
            current_consecutive_pto,
            peak_consecutive_pto: self
                .seen_paths
                .values()
                .map(|p| p.peak_consecutive_pto)
                .max(),
        }
    }

    fn log_paths(&self, report: &mut serde_json::Value) {
        let mut deltas = Vec::with_capacity(self.seen_paths.len());
        for (id, seen) in &self.seen_paths {
            let start = Path::sample_stats(&seen.start);
            let end = Path::sample_stats(&seen.last);
            let (loss, congestion) = seen.deltas().unzip();
            deltas.push(serde_json::json!({
                "pathId": id,
                "kind": seen.kind,
                "selectedAtEnd": self.selected_path_id.as_ref() == Some(id),
                "closedBeforeEnd": !seen.present,
                "transport": seen.transport,
                "deltaTxDatagrams": end.tx_datagrams.saturating_sub(start.tx_datagrams),
                "deltaRxDatagrams": end.rx_datagrams.saturating_sub(start.rx_datagrams),
                "deltaLostPackets": loss,
                "deltaCongestionEvents": congestion,
                "deltaSpuriousCongestionEvents": end.spurious_congestion_events.saturating_sub(start.spurious_congestion_events),
                "currentConsecutivePto": end.pto_count,
                "peakConsecutivePto": seen.peak_consecutive_pto,
                "endStats": path_stats_detail(seen.last),
            }));
        }
        let detail = &mut report["detail"];
        detail["startSelectedPathId"] = serde_json::json!(self.start_selected_path_id);
        detail["endSelectedPathId"] = serde_json::json!(self.selected_path_id);
        detail["startPaths"] = serde_json::json!(self.start_paths_json);
        detail["endPaths"] = self.paths_json().into();
        detail["pathDeltas"] = deltas.into();
    }

    fn log_session(&self, report: &mut serde_json::Value) {
        report["sessionId"] = serde_json::json!(self.session_id);
        report["stableId"] = self.connection.stable_id().into();
    }
}

fn decimal_mb_per_sec(bytes: u64, elapsed_ms: u64) -> f64 {
    if elapsed_ms == 0 {
        return 0.0;
    }
    bytes as f64 / (elapsed_ms as f64 * 1_000.0)
}

/// Owns the reservation even before the worker is first polled. Stop handles
/// are independent of the slot, so retaining one cannot keep the peer busy.
pub struct LinkThroughputRun {
    runtime: Arc<NativeClientRuntime>,
    slot: Slot,
    mode: LinkThroughputMode,
    cancel: CancellationToken,
}

impl NativeClient {
    pub fn reserve_link_throughput(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
    ) -> Result<LinkThroughputRun, LinkThroughputFailure> {
        let runtime = self.runtime();
        let cancel = CancellationToken::new();
        let slot = runtime
            .link_probes
            .claim(
                peer,
                PeerSlot::Outgoing {
                    cancel: cancel.clone(),
                },
            )
            .ok_or(LinkThroughputFailure::Busy)?;
        Ok(LinkThroughputRun {
            runtime,
            slot,
            mode,
            cancel,
        })
    }

    /// Measure until the safety cap. Use a reservation for manual cancellation.
    pub async fn probe_link_throughput(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
    ) -> LinkThroughputResult {
        match self.reserve_link_throughput(peer, mode) {
            Ok(run) => run.run(|_| {}).await,
            Err(failure) => LinkThroughputResult::failed(mode, failure),
        }
    }

    #[cfg(test)]
    async fn run_link_throughput_with_options(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
        max_duration: Duration,
        sample_interval: Duration,
        on_sample: impl FnMut(LinkThroughputSample) + Send,
    ) -> LinkThroughputResult {
        match self.reserve_link_throughput(peer, mode) {
            Ok(run) => {
                run.run_with_options(
                    max_duration,
                    sample_interval,
                    max_duration >= LINK_THROUGHPUT_SAFETY_CAP,
                    on_sample,
                )
                .await
            }
            Err(failure) => LinkThroughputResult::failed(mode, failure),
        }
    }
}

impl LinkThroughputResult {
    pub fn failed(mode: LinkThroughputMode, failure: LinkThroughputFailure) -> Self {
        Self {
            failure: Some(failure),
            ..Self::empty(mode)
        }
    }

    fn observe(&mut self, bytes: u64, elapsed_ms: u64, provenance: ThroughputProvenance) {
        self.provenance = provenance;
        self.bytes = bytes;
        self.elapsed_ms = elapsed_ms;
        self.mb_per_sec = decimal_mb_per_sec(bytes, elapsed_ms.max(1));
        self.mbps = self.mb_per_sec * 8.0;
    }

    fn empty(mode: LinkThroughputMode) -> Self {
        Self {
            provenance: ThroughputProvenance::NoSample,
            mode,
            streams: mode.streams(),
            bytes: 0,
            elapsed_ms: 0,
            mb_per_sec: 0.0,
            mbps: 0.0,
            observation: None,
            stop_reason: LinkThroughputStopReason::Failed,
            failure: None,
            detail: None,
        }
    }
}

impl LinkThroughputRun {
    pub fn stop_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub async fn run(
        self,
        on_sample: impl FnMut(LinkThroughputSample) + Send,
    ) -> LinkThroughputResult {
        self.run_with_options(
            LINK_THROUGHPUT_SAFETY_CAP,
            DEFAULT_SAMPLE_INTERVAL,
            true,
            on_sample,
        )
        .await
    }

    /// Stop this reservation at the caller's deadline, then allow the receiver
    /// to send its authoritative final byte count.
    pub(crate) async fn run_for(
        self,
        duration: Duration,
        grace: Duration,
        on_sample: impl FnMut(LinkThroughputSample) + Send,
    ) -> Result<LinkThroughputResult, tokio::time::error::Elapsed> {
        let stop = self.stop_token();
        let run = self.run(on_sample);
        tokio::pin!(run);
        match timeout(duration, &mut run).await {
            Ok(result) => Ok(result),
            Err(_) => {
                stop.cancel();
                timeout(grace, run).await
            }
        }
    }

    async fn run_with_options(
        self,
        max_duration: Duration,
        sample_interval: Duration,
        safety_cap_hit_is_cap: bool,
        mut on_sample: impl FnMut(LinkThroughputSample) + Send,
    ) -> LinkThroughputResult {
        use LinkThroughputFailure as Failure;
        let Self {
            runtime,
            slot,
            mode,
            cancel,
        } = self;
        #[cfg(windows)]
        let _high_res_timer = crate::desktop_stream::WindowsHighResTimerGuard::acquire();
        let peer = slot.peer;
        let mut result = LinkThroughputResult::empty(mode);
        let max_duration_ms = max_duration
            .as_millis()
            .clamp(1, u128::from(MAX_DURATION_MS)) as u32;
        let sample_interval_ms = sample_interval.as_millis().clamp(
            u128::from(MIN_SAMPLE_INTERVAL_MS),
            u128::from(MAX_SAMPLE_INTERVAL_MS),
        ) as u32;
        let request = ControlRequest {
            mode,
            max_duration_ms,
            sample_interval_ms,
        };
        let classify = runtime.resources.member_path_classifier();
        let interfaces = runtime.resources.endpoint().interfaces_state();
        let mut tracker: Option<PathTracker> = None;

        let outcome: Result<LinkThroughputStopReason, (Failure, Option<String>)> = async {
            if cancel.is_cancelled() {
                return Ok(LinkThroughputStopReason::ManualStop);
            }
            runtime
                .require_ready()
                .map_err(|_| (Failure::NotConnected, Some("本地节点尚未就绪".into())))?;
            let deadline = Instant::now() + SETUP;
            let Some(connection) = race_cancel(
                &cancel,
                timeout_at(
                    deadline,
                    runtime
                        .resources
                        .connect_member(EndpointAddr::new(peer), deadline),
                ),
            )
            .await
            .map_err(|_| (Failure::NotConnected, Some("建立成员会话超时".into())))?
            .transpose()
            .map_err(|_| (Failure::NotConnected, Some("无法建立成员会话".into())))?
            else {
                return Ok(LinkThroughputStopReason::ManualStop);
            };

            if mode.is_channel() {
                tracker = Some(PathTracker::capture(&connection, &classify, &interfaces));
            }

            let Some(mut control) = race_cancel(
                &cancel,
                timeout(SETUP, MemberService::LinkThroughput.open(&connection)),
            )
            .await
            .map_err(|_| (Failure::TimedOut, Some("打开测速控制流超时".into())))?
            .transpose()
            .map_err(|_| (Failure::PeerUnavailable, Some("无法打开测速控制流".into())))?
            else {
                return Ok(LinkThroughputStopReason::ManualStop);
            };
            let mut control_pending = PendingStream(Some(control.control()));
            let (ctrl_send, ctrl_recv) = control.streams();
            let mut ctrl_reader = MsgReader::new();
            let Some(()) = race_cancel(&cancel, timeout(SETUP, write_msg(ctrl_send, &request)))
                .await
                .map_err(|_| (Failure::TimedOut, Some("测速握手超时".into())))?
                .transpose()
                .map_err(|_| (Failure::PeerUnavailable, Some("发送测速请求失败".into())))?
            else {
                return Ok(LinkThroughputStopReason::ManualStop);
            };
            let Some(reply) = race_cancel(
                &cancel,
                timeout(SETUP, ctrl_reader.read::<ControlReply>(ctrl_recv)),
            )
            .await
            .map_err(|_| (Failure::TimedOut, Some("等待对端测速应答超时".into())))?
            .transpose()
            .map_err(|_| (Failure::PeerUnavailable, Some("读取对端测速应答失败".into())))?
            else {
                return Ok(LinkThroughputStopReason::ManualStop);
            };

            let stop_senders = cancel.child_token();
            let run_deadline = Instant::now() + request.max_duration();
            let mut senders = SenderGuard::new(stop_senders.clone());

            match (mode, reply) {
                (_, ControlReply::Busy) => {
                    return Err((Failure::Busy, Some("对端正在执行另一场测速".into())));
                }
                (_, ControlReply::TcpUnavailable) => {
                    return Err((
                        Failure::TcpUnreachable,
                        Some("对端无法监听临时裸 TCP 端口".into()),
                    ));
                }
                (m, ControlReply::ChannelReady { token }) if m.is_channel() => {
                    let Some(channels) = race_cancel(
                        &cancel,
                        open_throughput_channels(
                            &runtime.resources,
                            peer,
                            token,
                            m.streams(),
                            runtime.link_probes.budget.clone(),
                        ),
                    )
                    .await
                    .map_err(|error| {
                        (
                            Failure::PeerUnavailable,
                            Some(format!("打开可靠业务通道失败：{error}")),
                        )
                    })?
                    else {
                        return Ok(LinkThroughputStopReason::ManualStop);
                    };
                    for (channel, transport, pair) in channels {
                        let stop = stop_senders.clone();
                        senders.spawn(drive_sender_channel(
                            channel,
                            transport,
                            pair,
                            stop,
                            run_deadline,
                        ));
                    }
                }
                (m, ControlReply::TcpOffer { port, token, local_direct_ips }) if m.is_raw_tcp() => {
                    let Some(sockets) = await_raw_tcp_connect(
                        &cancel,
                        open_raw_tcp_streams(
                            &connection,
                            port,
                            token,
                            &local_direct_ips,
                            m.streams(),
                            Some(&interfaces),
                        ),
                    )
                    .await?
                    else {
                        result.detail = Some(
                            "裸 TCP 建连未完成即手动停止（对端可能位于 NAT 或防火墙后不可直连）"
                                .into(),
                        );
                        return Ok(LinkThroughputStopReason::ManualStop);
                    };
                    result.observation = Some(ThroughputObservation::RawTcp);
                    for socket in sockets {
                        let stop = stop_senders.clone();
                        senders.spawn(drive_sender_tcp(socket, stop, run_deadline));
                    }
                }
                _ => {
                    return Err((
                        Failure::PeerUnavailable,
                        Some("对端返回了不匹配的测速握手响应".into()),
                    ));
                }
            }

            // Continuous 1Hz loop driven by receiver-side authoritative ticks.
            let mut stop_reason = LinkThroughputStopReason::Completed;

            let worker_failure = |detail: String| {
                let failure = if mode.is_raw_tcp() {
                    Failure::TcpUnreachable
                } else {
                    Failure::PeerUnavailable
                };
                (failure, Some(format!("测速发送流中断：{detail}")))
            };

            let mut summary_deadline = None;
            let tick_timeout = request.sample_interval() + SETUP;
            let mut tick_deadline = Instant::now() + tick_timeout;
            let summary = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled(), if summary_deadline.is_none() => {
                        stop_reason = LinkThroughputStopReason::ManualStop;
                        let _ = senders.stop_and_drain().await;
                        let _ = timeout(SETUP, write_msg(ctrl_send, &ControlCommand::Stop)).await;
                        let _ = ctrl_send.finish();
                        tick_deadline = Instant::now() + tick_timeout;
                        summary_deadline = Some(tick_deadline);
                    }
                    _ = tokio::time::sleep_until(summary_deadline.unwrap_or_else(Instant::now)),
                        if summary_deadline.is_some() =>
                    {
                        break Err((Failure::TimedOut, "等待对端测速汇总超时"));
                    }
                    _ = tokio::time::sleep_until(run_deadline), if summary_deadline.is_none() => {
                        stop_reason = if safety_cap_hit_is_cap {
                            LinkThroughputStopReason::SafetyCapReached
                        } else {
                            LinkThroughputStopReason::Completed
                        };
                        if let Err(detail) = senders.stop_and_drain().await {
                            return Err(worker_failure(detail));
                        }
                        let _ = timeout(SETUP, write_msg(ctrl_send, &ControlCommand::Stop)).await;
                        let _ = ctrl_send.finish();
                        tick_deadline = Instant::now() + tick_timeout;
                        summary_deadline = Some(tick_deadline);
                    }
                    worker = senders.join_next(), if summary_deadline.is_none() && !senders.is_empty() => {
                        match worker {
                            Some(Ok(Ok(()))) | None => {}
                            Some(Ok(Err(detail))) => return Err(worker_failure(detail)),
                            Some(Err(join_err)) => return Err(worker_failure(format!("任务异常终止：{join_err}"))),
                        }
                    }
                    // A path may open, switch and close between receiver ticks. Keep
                    // draining the bounded stream without extending the tick deadline.
                    Some(event) = async { tracker.as_mut()?.events.next().await }, if tracker.is_some() => {
                        if let Some(tracker) = &mut tracker {
                            tracker.record_event(event, &classify, &interfaces);
                        }
                    }
                    event = timeout_at(tick_deadline, ctrl_reader.read::<ControlEvent>(ctrl_recv)) => {
                        tick_deadline = Instant::now() + tick_timeout;
                        match event {
                            Ok(Ok(ControlEvent::Tick { received_bytes, elapsed_ms })) => {
                                if !valid_final_sample((received_bytes, elapsed_ms), (result.bytes, result.elapsed_ms)) {
                                    continue;
                                }
                                let interval_bytes = received_bytes - result.bytes;
                                let interval_ms = elapsed_ms.saturating_sub(result.elapsed_ms).max(1);
                                result.observe(received_bytes, elapsed_ms, ThroughputProvenance::LastTick);

                                let observation = match &mut tracker {
                                    Some(tracker) => tracker.observe(&classify, &interfaces),
                                    None => ThroughputObservation::RawTcp,
                                };
                                let mb_per_sec = decimal_mb_per_sec(interval_bytes, interval_ms);
                                let mbps = mb_per_sec * 8.0;
                                let avg_mb_per_sec = decimal_mb_per_sec(received_bytes, elapsed_ms);
                                let avg_mbps = avg_mb_per_sec * 8.0;

                                let sample = LinkThroughputSample {
                                    mode,
                                    streams: mode.streams(),
                                    elapsed_ms,
                                    interval_ms,
                                    interval_bytes,
                                    total_bytes: received_bytes,
                                    mb_per_sec,
                                    mbps,
                                    avg_mb_per_sec,
                                    avg_mbps,
                                    observation,
                                };
                                let mut report = serde_json::json!({
                                    "event": "link-throughput-sample",
                                    "peer": peer,
                                    "detail": {
                                        "mode": mode.as_str(),
                                        "streams": mode.streams(),
                                        "elapsedMs": elapsed_ms,
                                        "intervalMs": interval_ms,
                                        "intervalBytes": interval_bytes,
                                        "totalBytes": received_bytes,
                                        "mbPerSec": (mb_per_sec * 100.0).round() / 100.0,
                                        "mbps": (mbps * 100.0).round() / 100.0,
                                        "avgMbPerSec": (avg_mb_per_sec * 100.0).round() / 100.0,
                                        "avgMbps": (avg_mbps * 100.0).round() / 100.0,
                                        "observation": observation,
                                    },
                                });
                                if let Some(tracker) = &tracker {
                                    tracker.log_session(&mut report);
                                }
                                emit_link(report);
                                on_sample(sample);
                            }
                            Ok(Ok(ControlEvent::Summary { received_bytes, elapsed_ms })) => {
                                let actual = (received_bytes, elapsed_ms);
                                if valid_final_sample(actual, (result.bytes, result.elapsed_ms)) {
                                    result.observe(received_bytes, elapsed_ms, ThroughputProvenance::ConfirmedSummary);
                                    break Ok(());
                                }
                                break Err((Failure::PeerUnavailable, "对端测速汇总与已确认数据不一致"));
                            }
                            Ok(Err(_)) => {
                                break Err((Failure::PeerUnavailable, "对端测速控制流关闭，未收到有效汇总"));
                            }
                            Err(_) => {
                                break Err((Failure::TimedOut, "等待对端测速采样超时"));
                            }
                        }
                    }
                    _ = connection.closed() => {
                        break Err((Failure::NotConnected, "测速期间成员会话已断开，未收到有效汇总"));
                    }
                }
            };

            match summary {
                Ok(()) => {
                    if let Err(detail) = senders.stop_and_drain().await
                        && stop_reason != LinkThroughputStopReason::ManualStop
                    {
                        return Err(worker_failure(detail));
                    }
                    control_pending.0 = None;
                    Ok(stop_reason)
                }
                Err((_, detail)) if stop_reason == LinkThroughputStopReason::ManualStop => {
                    result.detail = Some(format!("已手动停止，最终结果未确认：{detail}"));
                    Ok(stop_reason)
                }
                Err((failure, detail)) => Err((failure, Some(detail.into()))),
            }
        }
        .await;

        if let Some(tracker) = &mut tracker {
            result.observation = Some(tracker.observe(&classify, &interfaces));
        }

        match outcome {
            Ok(stop_reason) => {
                result.stop_reason = stop_reason;
            }
            Err((failure, detail)) => {
                result.failure = Some(failure);
                result.detail = detail;
                result.stop_reason = LinkThroughputStopReason::Failed;
            }
        }

        let mut report = serde_json::json!({
            "event": "link-throughput",
            "result": if result.failure.is_some() { "failed" }
                else if result.provenance == ThroughputProvenance::ConfirmedSummary { "ok" }
                else { "unconfirmed" },
            "peer": peer,
            "detail": {
                "mode": mode.as_str(),
                "streams": result.streams,
                "bytes": result.bytes,
                "elapsedMs": result.elapsed_ms,
                "mbPerSec": (result.mb_per_sec * 100.0).round() / 100.0,
                "mbps": (result.mbps * 100.0).round() / 100.0,
                "observation": result.observation,
                "stopReason": result.stop_reason.as_str(),
                "provenance": result.provenance,
                "failure": result.failure.map(LinkThroughputFailure::as_str),
                "failureDetail": result.detail,
            },
        });
        if let Some(tracker) = &tracker {
            tracker.log_session(&mut report);
            tracker.log_paths(&mut report);
        }
        emit_link(report);

        result
    }
}

async fn await_raw_tcp_connect<T>(
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = Result<T, String>>,
) -> Result<Option<T>, (LinkThroughputFailure, Option<String>)> {
    race_cancel(cancel, fut)
        .await
        .map_err(|detail| (LinkThroughputFailure::TcpUnreachable, Some(detail)))
}

async fn race_cancel<T, E>(
    cancel: &CancellationToken,
    future: impl Future<Output = Result<T, E>>,
) -> Result<Option<T>, E> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(None),
        result = future => result.map(Some),
    }
}

async fn open_throughput_channels(
    resources: &Arc<ResourceEndpoint>,
    peer: EndpointId,
    token: [u8; 16],
    streams: u8,
    budget: Arc<ChannelContext>,
) -> io::Result<Vec<(Arc<BusinessChannel>, ServiceTransport, ChannelStream)>> {
    let deadline = n0_future::time::Instant::now() + SETUP;
    timeout(
        SETUP,
        try_join_all((0..streams).map(|index| {
            let resources = resources.clone();
            let budget = budget.clone();
            async move {
                let contact = resources
                    .dial_service(
                        EndpointAddr::new(peer),
                        MemberService::LinkThroughputChannel,
                    )
                    .await
                    .map_err(io::Error::other)?;
                let (transport, channel_stream, request) = contact
                    .channel(MemberService::LinkThroughputChannel, None)
                    .await
                    .map_err(io::Error::other)?;
                let open = ThroughputChannelOpen {
                    request,
                    token,
                    index,
                };
                let pair = channel_stream
                    .open_throughput(&open, Some(deadline))
                    .await
                    .map_err(io::Error::other)?;
                let channel = Arc::new(BusinessChannel::new(budget, ChannelClass::Throughput));
                Ok::<_, io::Error>((channel, transport, pair))
            }
        })),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "打开可靠业务通道超时"))?
}

async fn drive_sender_channel(
    channel: Arc<BusinessChannel>,
    transport: ServiceTransport,
    pair: ChannelStream,
    stop: CancellationToken,
    deadline: Instant,
) -> Result<(), String> {
    let (mut writer, _reader) = BusinessChannel::direct_io(channel.clone());
    let carrier = ThroughputCarrier(transport);
    let stop_drive = stop.clone();
    let drive = async {
        let network = async {
            match channel.carry(pair, &carrier).await {
                Ok(()) => Ok(()),
                Err(ChannelError::Business(error)) => Err(error.into()),
                Err(ChannelError::RecoveryExpired) | Err(ChannelError::NetworkInterrupted) => {
                    Err(io::Error::from(io::ErrorKind::ConnectionAborted).into())
                }
            }
        };
        tokio::select! {
            biased;
            res = channel.run_direct(network) => match res {
                Ok(()) => Ok(()),
                Err(error) if !stop_drive.is_cancelled() && Instant::now() < deadline => {
                    Err(error.to_string())
                }
                Err(_) => Ok(()),
            },
            _ = async {
                stop_drive.cancelled().await;
                tokio::time::sleep(DRAIN_STOP_GRACE).await;
            } => Ok(()),
        }
    };
    let pump = async {
        let mut pump_err: Option<String> = None;
        loop {
            if stop.is_cancelled() || Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                res = writer.write_bytes(CHUNK.clone()) => {
                    if let Err(error) = res {
                        if !stop.is_cancelled() && Instant::now() < deadline {
                            pump_err = Some(error.to_string());
                        }
                        break;
                    }
                }
            }
            tokio::task::consume_budget().await;
        }
        if pump_err.is_some() {
            writer.abort();
        } else {
            let _ = writer.finish();
        }
        pump_err.map_or(Ok(()), Err)
    };
    let (drive_res, pump_res) = tokio::join!(drive, pump);
    pump_res.and(drive_res)
}

async fn open_raw_tcp_streams(
    connection: &MemberConnection,
    port: u16,
    token: [u8; 16],
    local_direct_ips: &[IpAddr],
    streams: u8,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Result<Vec<TcpStream>, String> {
    let candidate_addrs = tcp_candidates(connection, port, local_direct_ips, interfaces);
    connect_raw_tcp_candidates(&candidate_addrs, token, streams, Instant::now() + SETUP).await
}

/// A READY reply qualifies this address without claiming a receiver data slot.
async fn probe_raw_tcp(addr: SocketAddr, token: [u8; 16]) -> Result<TcpStream, String> {
    let mut socket = TcpStream::connect(addr)
        .await
        .map_err(|error| format!("{addr}: {error}"))?;
    let _ = socket.set_nodelay(true);
    socket
        .write_all(&token)
        .await
        .map_err(|error| format!("{addr} 写入握手失败：{error}"))?;
    if socket
        .read_u8()
        .await
        .map_err(|error| format!("{addr} 读取应答失败：{error}"))?
        != RAW_TCP_READY
    {
        return Err(format!("{addr} 对端拒绝了裸 TCP 测速令牌"));
    }
    Ok(socket)
}

async fn connect_raw_tcp_candidates(
    candidate_addrs: &[SocketAddr],
    token: [u8; 16],
    streams: u8,
    deadline: Instant,
) -> Result<Vec<TcpStream>, String> {
    if candidate_addrs.is_empty() {
        return Err("当前会话无可用直连 IP（仅中继路径），无法建立裸 TCP 基线".into());
    }
    let connect = async {
        let mut errors = Vec::new();
        let mut winning = None;
        for (idx, &addr) in candidate_addrs.iter().enumerate() {
            // Dial one address at a time in priority order. A timed-out probe
            // drops its socket without committing, even if it got as far as
            // the same receiver's READY reply.
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let remaining_candidates =
                u32::try_from(candidate_addrs.len() - idx).unwrap_or(u32::MAX);
            let probe_deadline = deadline.min(now + remaining / remaining_candidates);
            match timeout_at(probe_deadline, probe_raw_tcp(addr, token)).await {
                Ok(Ok(socket)) if Instant::now() < probe_deadline => {
                    winning = Some((addr, socket));
                    break;
                }
                Ok(Err(error)) => errors.push(error),
                Ok(Ok(_)) | Err(_) => errors.push(format!("{addr} 建连或等待测速应答超时")),
            }
        }
        let Some((addr, first)) = winning else {
            return Err(format!("直连裸 TCP 端口不可达（{}）", errors.join("; ")));
        };
        let mut selected = vec![first];
        selected.extend(try_join_all((1..streams).map(|_| probe_raw_tcp(addr, token))).await?);
        // Select the whole group before starting any data streams. There is
        // no address fallback after a COMMIT may have reached the receiver.
        try_join_all(selected.iter_mut().map(|socket| async move {
            if Instant::now() >= deadline {
                return Err(format!("{addr} 裸 TCP 建流超时"));
            }
            socket
                .write_u8(RAW_TCP_COMMIT)
                .await
                .map_err(|error| format!("{addr} 提交测速流失败：{error}"))
        }))
        .await?;
        Ok(selected)
    };
    timeout_at(deadline, connect).await.map_err(|_| {
        let tried: Vec<String> = candidate_addrs.iter().map(ToString::to_string).collect();
        format!("裸 TCP 建连超时（候选：{}）", tried.join(", "))
    })?
}

async fn drive_sender_tcp(
    mut socket: TcpStream,
    stop: CancellationToken,
    deadline: Instant,
) -> Result<(), String> {
    let chunk = CHUNK.clone();
    loop {
        if stop.is_cancelled() || Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            res = socket.write_all(&chunk) => {
                if let Err(error) = res {
                    if !stop.is_cancelled() && Instant::now() < deadline {
                        return Err(error.to_string());
                    }
                    break;
                }
            }
        }
        tokio::task::consume_budget().await;
    }
    let _ = socket.shutdown().await;
    Ok(())
}

fn tcp_listener() -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
    socket.listen(16)?;
    TcpListener::from_std(socket.into())
}

fn local_ips(connection: &MemberConnection, resources: &ResourceEndpoint) -> Vec<IpAddr> {
    let interfaces = resources.endpoint().interfaces_state();
    let path_ips = connection.paths();
    let paths = path_ips
        .iter()
        .filter_map(|path| path_local_ip(path.local_addr()));
    let endpoint = resources.endpoint().addr();
    let mut ordered = Vec::new();
    for ip in interfaces
        .ordered_local_ips()
        .into_iter()
        .chain(paths)
        .chain(endpoint.ip_addrs().map(SocketAddr::ip))
        .map(|ip| ip.to_canonical())
    {
        if iroh::address_scope::is_advertisable_ip(ip) && !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    // Keep interface-aware AddressScope priority (PrivateLan -> Public -> Overlay).
    ordered
        .sort_by_key(|&ip| iroh::AddressScope::option_rank(interfaces.classify_local_ip_scope(ip)));
    ordered.truncate(MAX_IPS);
    ordered
}

fn tcp_candidates(
    connection: &MemberConnection,
    port: u16,
    local_direct_ips: &[IpAddr],
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Vec<SocketAddr> {
    // Do not turn a peer-provided IP list into arbitrary outbound connections:
    // use only physical addresses observed on this authenticated member session.
    let mut candidates = Vec::new();
    for path in connection.paths().iter() {
        let Some((remote, scope)) =
            observe_transport(path.remote_addr(), path.local_addr(), interfaces)
        else {
            continue;
        };
        let ip = remote.ip().to_canonical();
        let address = SocketAddr::new(ip, port);
        if iroh::address_scope::is_advertisable_ip(ip) || ip.is_loopback() {
            let priority = match interfaces {
                Some(state) => state.socket_addr_priority_for_scope(address, None, scope),
                None => iroh::address_scope::socket_addr_scope_rank(address, None, None),
            };
            candidates.push((
                !path.is_selected(),
                !local_direct_ips.contains(&ip),
                priority,
            ));
        }
    }
    // Rank before deduplicating: the same peer may have multiple local bindings.
    candidates.sort_unstable();
    let mut ordered = Vec::new();
    for (_, _, (_, _, _, address)) in candidates {
        if !ordered.contains(&address) {
            ordered.push(address);
            if ordered.len() == MAX_IPS {
                break;
            }
        }
    }
    ordered
}

async fn authenticate(socket: &mut TcpStream, token: [u8; 16]) -> io::Result<()> {
    let mut received = [0; 16];
    timeout(Duration::from_secs(1), socket.read_exact(&mut received)).await??;
    if received != token {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

async fn serve_tcp_continuous(
    listener: TcpListener,
    run: Arc<ReceiverRun>,
    setup_deadline: Instant,
) -> io::Result<()> {
    let token = run.token;
    let streams = run.streams;
    let mut handshakes = FuturesUnordered::new();
    let mut drains = FuturesUnordered::new();
    for _ in 0..streams {
        let socket = loop {
            tokio::select! {
                biased;
                _ = run.cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep_until(setup_deadline) => return Err(io::ErrorKind::TimedOut.into()),
                _ = drains.next(), if !drains.is_empty() => {}
                candidate = handshakes.next(), if !handshakes.is_empty() => {
                    if let Some(Ok(socket)) = candidate {
                        break socket;
                    }
                }
                incoming = listener.accept(), if handshakes.len() < usize::from(streams) + 4 => {
                    let (mut socket, _) = incoming?;
                    handshakes.push(async move {
                        authenticate(&mut socket, token).await?;
                        socket.write_u8(RAW_TCP_READY).await?;
                        if socket.read_u8().await? != RAW_TCP_COMMIT {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        Ok::<_, io::Error>(socket)
                    });
                }
            }
        };
        let guard = run.enter_stream();
        let run_drain = run.as_ref();
        drains.push(async move {
            let _guard = guard;
            let mut socket = socket;
            let _ = drain_into_run(&mut socket, run_drain).await;
        });
    }
    drop(listener);
    drop(handshakes);
    while drains.next().await.is_some() {}
    Ok(())
}

async fn drain_into_run(
    reader: &mut (impl AsyncRead + Unpin),
    run: &ReceiverRun,
) -> io::Result<()> {
    let mut scratch = vec![0u8; CHUNK.len()];
    loop {
        let read = tokio::select! {
            biased;
            _ = run.cancel.cancelled() => break,
            res = reader.read(&mut scratch) => res?,
        };
        if read == 0 {
            break;
        }
        run.record_bytes(read);
        tokio::task::consume_budget().await;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        manual_admission::AdmissionStage, resources::ResourceConfig, tcp_transport::TcpTransport,
    };
    use std::net::Ipv4Addr;

    #[test]
    fn link_throughput_rejects_unbounded_requests() {
        let zero_dur = ControlRequest {
            mode: LinkThroughputMode::Channel1,
            max_duration_ms: 0,
            sample_interval_ms: 1000,
        };
        assert!(zero_dur.validate().is_err());

        let over_cap = ControlRequest {
            mode: LinkThroughputMode::Channel4,
            max_duration_ms: MAX_DURATION_MS + 1,
            sample_interval_ms: 1000,
        };
        assert!(over_cap.validate().is_err());

        let fast_interval = ControlRequest {
            mode: LinkThroughputMode::RawTcp1,
            max_duration_ms: 10_000,
            sample_interval_ms: MIN_SAMPLE_INTERVAL_MS - 1,
        };
        assert!(fast_interval.validate().is_err());

        let valid_cap = ControlRequest {
            mode: LinkThroughputMode::Channel4,
            max_duration_ms: MAX_DURATION_MS,
            sample_interval_ms: 1000,
        };
        assert!(valid_cap.validate().is_ok());
    }

    async fn assert_closed_without_reply(socket: &mut TcpStream) {
        let ended = timeout(Duration::from_secs(2), socket.read(&mut [0]))
            .await
            .unwrap();
        assert!(
            match &ended {
                Ok(0) => true,
                Err(error) => error.kind() == io::ErrorKind::ConnectionReset,
                _ => false,
            },
            "unexpected response: {ended:?}"
        );
    }

    pub(crate) async fn admitted_pair() -> (tempfile::TempDir, Arc<NativeClient>, Arc<NativeClient>)
    {
        let temp = tempfile::tempdir().unwrap();
        let config = ResourceConfig {
            replacement: Some(Vec::new()),
            tcp_listen: Some((Ipv4Addr::LOCALHOST, 0).into()),
            lan_discovery: crate::resources::LanDiscovery::Disabled,
            port_mapping: crate::resources::PortMapping::disabled(),
            ..ResourceConfig::default()
        };
        let provider = NativeClient::create_with_resources(
            temp.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            config.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card_to(temp.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let invitation = provider
            .issue_precode(crate::service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let consumer = NativeClient::join_with_resources(
            &temp.path().join("consumer"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            config,
        )
        .await
        .unwrap();
        assert_eq!(
            consumer.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        let connection = consumer
            .runtime()
            .resources
            .connect_member(provider.address(), Instant::now() + SETUP)
            .await
            .unwrap();
        // Only the QUIC client can open a second path on this original.
        let (sender, receiver) = if connection.side().is_client() {
            (consumer, provider)
        } else {
            (provider, consumer)
        };
        (temp, Arc::new(sender), Arc::new(receiver))
    }

    #[test]
    fn path_readings_distinguish_estimates_and_resetting_gauges_from_counters() {
        let mut stats = PathStats::default();
        stats.rtt = Duration::from_millis(333);
        let mut path = SeenPath::new(
            MemberPathKind::Direct,
            serde_json::json!({"transport": "udp"}),
        );
        path.update(stats);
        assert_eq!(MemberPathQuality::from(stats).rtt_us, None);
        assert_eq!(path.deltas(), None);
        assert_eq!(path.peak_consecutive_pto, 0);

        stats.udp_tx.datagrams = 10;
        stats.pto_count = 2;
        path.update(stats);
        assert_eq!(path.deltas(), Some((0, 0)));
        assert_eq!(path_stats_detail(path.last)["currentConsecutivePto"], 2);
        stats.pto_count = 0;
        stats.lost_packets = 3;
        stats.congestion_events = 1;
        path.update(stats);
        assert_eq!(path_stats_detail(path.last)["currentConsecutivePto"], 0);
        assert_eq!(path.peak_consecutive_pto, 2);
        assert_eq!(path.deltas(), Some((3, 1)));
    }

    async fn prepare_paths(sender: &NativeClient, receiver: &NativeClient) -> MemberConnection {
        let runtime = sender.runtime();
        let connection = runtime
            .resources
            .connect_member(receiver.address(), Instant::now() + SETUP)
            .await
            .unwrap();
        assert!(connection.side().is_client());
        let udp = receiver
            .runtime()
            .resources
            .endpoint()
            .bound_sockets()
            .into_iter()
            .find(|addr| addr.is_ipv4() && addr.ip().is_loopback())
            .unwrap();
        let tcp = TcpTransport::address(receiver.tcp_listen_addrs()[0]);
        timeout(SETUP, async {
            for remote in [TransportAddr::Ip(udp), TransportAddr::Custom(tcp)] {
                // Path IDs are replenished asynchronously after retirement.
                while !connection
                    .paths()
                    .iter()
                    .any(|p| p.remote_addr() == &remote)
                {
                    match runtime
                        .resources
                        .endpoint()
                        .open_data_transport_path(connection.connection(), remote.clone())
                        .await
                    {
                        Ok(()) => break,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        Err(err) => panic!("open {remote:?}: {err}"),
                    }
                }
                let probe = loop {
                    if let Some(path) = connection
                        .paths()
                        .iter()
                        .find(|p| p.remote_addr() == &remote)
                    {
                        break path.start_fresh_probe().unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                };
                while !probe.is_acknowledged().unwrap() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
        .await
        .expect("two ACK-backed paths on the admitted session");
        connection
    }

    fn assert_throughput_log(
        rows: &[serde_json::Value],
        samples: &[LinkThroughputSample],
        result: &LinkThroughputResult,
        closures: &[(String, PathStats)],
    ) {
        let (summary, ticks) = rows.split_last().unwrap();
        assert_eq!(ticks.len(), samples.len());
        for (row, sample) in ticks.iter().zip(samples) {
            assert_eq!(row["event"], "link-throughput-sample");
            assert_eq!(row["detail"]["totalBytes"], sample.total_bytes);
            assert_eq!(
                row["detail"]["observation"],
                serde_json::json!(sample.observation)
            );
        }
        assert_eq!(summary["event"], "link-throughput");
        let detail = &summary["detail"];
        assert_eq!(detail["bytes"], result.bytes);
        assert_eq!(detail["provenance"], serde_json::json!(result.provenance));
        assert_eq!(detail["observation"], serde_json::json!(result.observation));
        if result.mode.is_raw_tcp() {
            for row in rows {
                assert_eq!(
                    row["detail"]["observation"],
                    serde_json::json!({"transport":"raw_tcp"})
                );
                assert!(row.get("sessionId").is_none());
                assert!(row.get("stableId").is_none());
                let text = row["detail"].to_string().to_lowercase();
                for forbidden in ["path", "rtt", "lost", "congestion", "pto"] {
                    assert!(!text.contains(forbidden), "{forbidden} in {row}");
                }
            }
            return;
        }
        assert_eq!(closures.len(), 2);
        for (index, (id, stats)) in closures.iter().enumerate() {
            assert_closed_path(detail, id, *stats, index == 0);
        }
        assert!(!detail.to_string().contains("deltaPtoCount"));
    }

    fn assert_closed_path(
        detail: &serde_json::Value,
        closed_id: &str,
        closed_stats: PathStats,
        present_at_start: bool,
    ) {
        let closed = detail["pathDeltas"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pathId"] == closed_id)
            .unwrap();
        assert_eq!(closed["closedBeforeEnd"], true);
        assert_eq!(closed["selectedAtEnd"], false);
        assert_eq!(closed["endStats"], path_stats_detail(closed_stats));
        let baseline = detail["startPaths"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pathId"] == closed_id)
            .map(|p| &p["stats"]);
        assert_eq!(baseline.is_some(), present_at_start);
        for (key, counter) in [
            ("deltaTxDatagrams", "txDatagrams"),
            ("deltaRxDatagrams", "rxDatagrams"),
            ("deltaLostPackets", "lostPackets"),
            ("deltaCongestionEvents", "congestionEvents"),
            ("deltaSpuriousCongestionEvents", "spuriousCongestionEvents"),
        ] {
            let start = baseline
                .and_then(|stats| stats[counter].as_u64())
                .unwrap_or(0);
            let end = closed["endStats"][counter].as_u64().unwrap();
            assert_eq!(closed[key], end - start, "{key}");
        }
        assert!(closed["deltaTxDatagrams"].as_u64().unwrap() > 0);
        assert_eq!(closed["currentConsecutivePto"], closed_stats.pto_count);
        if !present_at_start {
            assert_eq!(closed["currentConsecutivePto"], 0);
            assert!(closed["peakConsecutivePto"].as_u64().unwrap() >= 2);
        }
    }

    #[tokio::test]
    async fn reservation_survives_early_stop_and_cli_timeout_cannot_stop_a_successor() {
        let (_dir, client, provider) = admitted_pair().await;
        let peer = provider.address().id;
        let reserve = || client.reserve_link_throughput(peer, LinkThroughputMode::Channel1);

        drop(reserve().unwrap());
        drop(reserve().unwrap().run(|_| unreachable!()));
        let first = reserve().unwrap();
        let stop = first.stop_token();
        let pending = first.run(|_| panic!("sample after pre-poll stop"));
        stop.cancel();
        assert!(matches!(reserve(), Err(LinkThroughputFailure::Busy)));
        let stopped = pending.await;
        assert_eq!(stopped.stop_reason, LinkThroughputStopReason::ManualStop);
        assert_eq!((stopped.bytes, stopped.failure), (0, None));
        assert_eq!(stopped.provenance, ThroughputProvenance::NoSample);

        let other = client
            .reserve_link_throughput(client.address().id, LinkThroughputMode::RawTcp1)
            .unwrap();
        let cli = reserve().unwrap();
        let cli_stop = cli.stop_token();
        stop.cancel();
        assert!(!cli_stop.is_cancelled());
        let result = cli
            .run_for(Duration::from_millis(250), SETUP, |_| {})
            .await
            .unwrap();
        assert_eq!(result.stop_reason, LinkThroughputStopReason::ManualStop);
        assert!(!other.stop_token().is_cancelled());
        drop(other);
        let successor = reserve().unwrap();
        cli_stop.cancel();
        assert!(!successor.stop_token().is_cancelled());
        drop(successor);
        Arc::try_unwrap(client).ok().unwrap().close().await.unwrap();
        Arc::try_unwrap(provider)
            .ok()
            .unwrap()
            .close()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn link_throughput_all_four_modes_emit_samples_and_respect_stop_and_mutex() {
        use crate::native_client::LinkLog;

        let (dir, consumer, provider) = admitted_pair().await;
        let peer = provider.address().id;

        // 1. Retire the selected QUIC path after the receiver confirms payload.
        // The TCP baseline uses separate OS sockets throughout this handoff.
        for mode in [
            LinkThroughputMode::Channel1,
            LinkThroughputMode::Channel4,
            LinkThroughputMode::RawTcp1,
            LinkThroughputMode::RawTcp4,
        ] {
            let connection = prepare_paths(&consumer, &provider).await;
            let initial = connection.paths();
            let mut events = connection.path_events();
            let sampled_pto = Notify::new();
            let observe_closures = async {
                let mut closures = Vec::new();
                while let Some(event) = events.next().await {
                    let PathEvent::Closed { id, last_stats, .. } = event else {
                        continue;
                    };
                    closures.push((id.to_string(), *last_stats));
                    if mode.is_raw_tcp() || closures.len() == 2 {
                        return closures;
                    }
                    // Restore the carrier under a new ID. Its baseline must
                    // be zero, not the old ID's counters.
                    let restored = prepare_paths(&consumer, &provider).await;
                    assert_eq!(restored.stable_id(), connection.stable_id());
                    let paths = restored.paths();
                    let mid = paths
                        .iter()
                        .find(|p| initial.get(p.id()).is_none())
                        .unwrap();
                    assert!(mid.transport_sample().measured_rtt.is_some());
                    assert_eq!(mid.transport_sample().pto_count, 0);
                    // Let the real gauge rise until a receiver tick has sampled
                    // it. Scheduling can skip values; a fresh ACK must reset it.
                    let hold = Arc::new(std::sync::atomic::AtomicBool::new(true));
                    restored.test_suppress_path_acks(mid.id(), hold.clone());
                    let _probe = mid.start_fresh_probe().unwrap();
                    sampled_pto.notified().await;
                    hold.store(false, Ordering::Release);
                    let recovery = mid.start_fresh_probe().unwrap();
                    while !recovery.is_acknowledged().unwrap() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    assert_eq!(mid.transport_sample().pto_count, 0);
                    mid.close().unwrap();
                }
                panic!("session ended before the path closed");
            };
            let file = dir.path().join(format!("{}.jsonl", mode.as_str()));
            let log = LinkLog::start(&file).unwrap();
            let mut samples = Vec::new();
            let mut retired = None;
            let mut receiver = None;
            let mut switched = false;
            let run = consumer.run_link_throughput_with_options(
                peer,
                mode,
                Duration::from_millis(if mode.is_channel() { 1600 } else { 800 }),
                Duration::from_millis(80),
                |sample| {
                    let paths = connection.paths();
                    if let ThroughputObservation::MemberChannel {
                        peak_consecutive_pto: Some(2..),
                        ..
                    } = sample.observation
                        && paths.iter().any(|p| {
                            initial.get(p.id()).is_none() && p.transport_sample().pto_count >= 2
                        })
                    {
                        sampled_pto.notify_one();
                    }
                    if let Some(selected) = paths.iter().find(|p| p.is_selected()) {
                        if let Some((id, bytes)) = retired {
                            switched |= selected.id() != id && sample.total_bytes > bytes;
                        } else if sample.total_bytes > 0 {
                            let runtime = provider.runtime();
                            let active = runtime.link_probes.active.lock().unwrap();
                            let Some(PeerSlot::Incoming { run }) =
                                active.get(&consumer.address().id)
                            else {
                                panic!("missing active receiver");
                            };
                            receiver = Some(run.clone());
                            retired = Some((selected.id(), sample.total_bytes));
                            selected.close().unwrap();
                        }
                    }
                    samples.push(sample);
                },
            );
            let (result, closures) = tokio::join!(run, timeout(SETUP, observe_closures));
            let closures = closures.expect("QUIC path retirement");
            log.finish().unwrap();
            assert_eq!(
                result.failure, None,
                "mode={mode:?} detail={:?}",
                result.detail
            );
            assert_eq!(result.mode, mode);
            assert_eq!(result.streams, mode.streams());
            assert!(result.bytes > 0, "mode={mode:?} received 0 bytes");
            assert_eq!(
                result.bytes,
                receiver.unwrap().received_bytes.load(Ordering::Relaxed)
            );
            assert!(result.mb_per_sec > 0.0, "mode={mode:?} rate was 0");
            assert_eq!(result.mbps, 8.0 * result.mb_per_sec);
            assert_eq!(result.stop_reason, LinkThroughputStopReason::Completed);
            assert!(switched, "no live payload after {mode:?} path change");
            let (closed_id, _) = retired.unwrap();
            assert_eq!(closures[0].0, closed_id.to_string());
            assert!(closures[0].1.acknowledgment.is_some());
            if mode.is_raw_tcp() {
                assert!(
                    samples
                        .iter()
                        .all(|s| s.observation == ThroughputObservation::RawTcp)
                );
                assert_eq!(result.observation, Some(ThroughputObservation::RawTcp));
            } else {
                for observation in [
                    samples.last().unwrap().observation,
                    result.observation.unwrap(),
                ] {
                    assert!(
                        matches!(
                            observation,
                            ThroughputObservation::MemberChannel {
                                rtt_us: Some(_),
                                lost_packets_delta: Some(_),
                                congestion_events_delta: Some(_),
                                path_switches: 1..,
                                current_consecutive_pto: Some(_),
                                peak_consecutive_pto: Some(2..),
                                ..
                            }
                        ),
                        "{mode:?}: {observation:?}"
                    );
                }
            }
            let rows: Vec<_> = std::fs::read_to_string(file)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|row| {
                    row["peer"] == serde_json::json!(peer)
                        && matches!(
                            row["event"].as_str(),
                            Some("link-throughput-sample" | "link-throughput")
                        )
                })
                .collect();
            assert_throughput_log(&rows, &samples, &result, &closures);
        }

        // 2. Manual stop cancels only the reserved continuous probe.
        let run = consumer
            .reserve_link_throughput(peer, LinkThroughputMode::Channel4)
            .unwrap();
        let stop = run.stop_token();
        let stop_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(260)).await;
            stop.cancel();
        });
        let started = Instant::now();
        let mut live_samples = Vec::new();
        let stopped = run
            .run_with_options(
                LINK_THROUGHPUT_SAFETY_CAP,
                Duration::from_millis(80),
                true,
                |sample| live_samples.push(sample),
            )
            .await;
        stop_handle.await.unwrap();
        assert_eq!(stopped.failure, None, "detail={:?}", stopped.detail);
        assert_eq!(stopped.stop_reason, LinkThroughputStopReason::ManualStop);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "manual stop took too long: {:?}",
            started.elapsed()
        );
        assert!(stopped.bytes > 0);
        assert!(
            live_samples.len() >= 2,
            "expected multiple periodic samples before stop, got {}",
            live_samples.len()
        );

        // 3. Concurrent probe to the same peer is mutually excluded with Busy.
        let first_client = consumer.clone();
        let first_task = tokio::spawn(async move {
            first_client
                .run_link_throughput_with_options(
                    peer,
                    LinkThroughputMode::Channel1,
                    Duration::from_millis(400),
                    Duration::from_millis(100),
                    |_| {},
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        let second = consumer
            .run_link_throughput_with_options(
                peer,
                LinkThroughputMode::RawTcp1,
                Duration::from_millis(200),
                Duration::from_millis(100),
                |_| {},
            )
            .await;
        assert_eq!(second.failure, Some(LinkThroughputFailure::Busy));
        let first = first_task.await.unwrap();
        assert_eq!(first.failure, None);
        assert_eq!(first.provenance, ThroughputProvenance::ConfirmedSummary);

        // 4. Raw TCP unauthorized / bad-token probe cannot inject bytes or claim a session,
        // and dropping the control stream closes the listener and releases the slot.
        let deadline = Instant::now() + SETUP;
        let conn = consumer
            .runtime()
            .resources
            .connect_member(EndpointAddr::new(peer), deadline)
            .await
            .unwrap();
        let mut control = MemberService::LinkThroughput.open(&conn).await.unwrap();
        let cancel = PendingStream(Some(control.control()));
        let (send, recv) = control.streams();
        write_msg(
            send,
            &ControlRequest {
                mode: LinkThroughputMode::RawTcp1,
                max_duration_ms: 5_000,
                sample_interval_ms: 200,
            },
        )
        .await
        .unwrap();
        let mut test_reader = MsgReader::new();
        let reply: ControlReply = test_reader.read(recv).await.unwrap();
        let (port, token) = match reply {
            ControlReply::TcpOffer { port, token, .. } => (port, token),
            other => panic!("expected TcpOffer, got {other:?}"),
        };
        let addr = (Ipv4Addr::LOCALHOST, port);
        let mut unauthorized = TcpStream::connect(addr).await.unwrap();
        unauthorized.shutdown().await.unwrap();
        assert_closed_without_reply(&mut unauthorized).await;
        let mut wrong_socket = TcpStream::connect(addr).await.unwrap();
        let mut wrong = token;
        wrong[0] ^= 0xff;
        wrong_socket.write_all(&wrong).await.unwrap();
        assert_closed_without_reply(&mut wrong_socket).await;

        let busy = consumer
            .run_link_throughput_with_options(
                peer,
                LinkThroughputMode::RawTcp1,
                Duration::from_millis(200),
                Duration::from_millis(100),
                |_| {},
            )
            .await;
        assert_eq!(busy.failure, Some(LinkThroughputFailure::Busy));

        let mut authorized = TcpStream::connect(addr).await.unwrap();
        authorized.write_all(&token).await.unwrap();
        assert_eq!(
            timeout(SETUP, authorized.read_u8()).await.unwrap().unwrap(),
            RAW_TCP_READY
        );
        authorized.write_u8(RAW_TCP_COMMIT).await.unwrap();
        authorized.write_all(b"payload").await.unwrap();
        drop(cancel);
        drop(control);
        assert_closed_without_reply(&mut authorized).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let after = consumer
            .run_link_throughput_with_options(
                peer,
                LinkThroughputMode::RawTcp1,
                Duration::from_millis(220),
                Duration::from_millis(80),
                |_| {},
            )
            .await;
        assert_eq!(after.failure, None, "detail={:?}", after.detail);

        // 5. Aborting the outer throughput future immediately cancels/aborts all
        // spawned sender workers and releases both local and peer slots without
        // waiting for the long run duration.
        let (abort_tx, mut abort_rx) = tokio::sync::mpsc::unbounded_channel();
        let abort_consumer = consumer.clone();
        let aborted_handle = tokio::spawn(async move {
            abort_consumer
                .run_link_throughput_with_options(
                    peer,
                    LinkThroughputMode::Channel4,
                    Duration::from_secs(60),
                    Duration::from_millis(80),
                    move |sample| {
                        let _ = abort_tx.send(sample);
                    },
                )
                .await
        });
        let first_abort_sample = timeout(Duration::from_secs(3), abort_rx.recv())
            .await
            .expect("aborted run emitted initial sample")
            .expect("sample received");
        assert!(first_abort_sample.total_bytes > 0);
        aborted_handle.abort();
        let _ = aborted_handle.await;
        tokio::time::sleep(Duration::from_millis(180)).await;
        let post_abort = consumer
            .run_link_throughput_with_options(
                peer,
                LinkThroughputMode::Channel1,
                Duration::from_millis(220),
                Duration::from_millis(80),
                |_| {},
            )
            .await;
        assert_eq!(
            post_abort.failure, None,
            "slot must be released promptly after outer future abort: detail={:?}",
            post_abort.detail
        );
        assert!(post_abort.bytes > 0);

        // 6. SafetyCapReached branch reports explicit SafetyCapReached stop reason.
        let mut cap_samples = Vec::new();
        let cap_result = consumer
            .reserve_link_throughput(peer, LinkThroughputMode::Channel1)
            .unwrap()
            .run_with_options(
                Duration::from_millis(220),
                Duration::from_millis(80),
                true,
                |sample| cap_samples.push(sample),
            )
            .await;
        assert_eq!(cap_result.failure, None, "detail={:?}", cap_result.detail);
        assert_eq!(
            cap_result.stop_reason,
            LinkThroughputStopReason::SafetyCapReached
        );
        assert!(cap_result.bytes > 0);
        assert!(!cap_samples.is_empty());

        Arc::try_unwrap(consumer)
            .ok()
            .unwrap()
            .close()
            .await
            .unwrap();
        Arc::try_unwrap(provider)
            .ok()
            .unwrap()
            .close()
            .await
            .unwrap();
    }

    #[test]
    fn final_sample_must_confirm_previous_ticks() {
        let mut sample = LinkThroughputResult::empty(LinkThroughputMode::Channel1);
        sample.observe(128, 30, ThroughputProvenance::LastTick);
        let tick = miocube_types::host_ipc::ThroughputResultDto::from(&sample);
        assert!(valid_final_sample(
            (128, 30),
            (sample.bytes, sample.elapsed_ms)
        ));
        sample.observe(128, 30, ThroughputProvenance::ConfirmedSummary);
        let confirmed = miocube_types::host_ipc::ThroughputResultDto::from(&sample);
        assert_eq!(tick.bytes, confirmed.bytes);
        assert_eq!(tick.provenance, ThroughputProvenance::LastTick);
        assert_eq!(confirmed.provenance, ThroughputProvenance::ConfirmedSummary);
        assert!(valid_final_sample((0, 0), (0, 0)));
        assert!(valid_final_sample((128, 30), (64, 20)));
        assert!(!valid_final_sample((63, 30), (64, 20)));
        assert!(!valid_final_sample((128, 19), (64, 20)));
        assert!(!valid_final_sample((128, 0), (0, 0)));
    }

    #[tokio::test]
    async fn late_ready_does_not_claim_a_raw_tcp_data_stream() {
        for streams in [1, 4] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let ready_addr = listener.local_addr().unwrap();
            let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let delayed_addr = proxy.local_addr().unwrap();
            let token = [7; 16];
            let run = ReceiverRun::new(token, streams);
            let deadline = Instant::now() + Duration::from_secs(2);
            let receiver = serve_tcp_continuous(listener, run.clone(), deadline);
            let (measured, release_proxy) = tokio::sync::oneshot::channel();
            let hold_first_reply = async {
                let (mut front, _) = proxy.accept().await.unwrap();
                let mut back = TcpStream::connect(ready_addr).await.unwrap();
                let mut handshake = [0; 16];
                front.read_exact(&mut handshake).await.unwrap();
                back.write_all(&handshake).await.unwrap();
                assert_eq!(back.read_u8().await.unwrap(), RAW_TCP_READY);
                assert_eq!(front.read(&mut [0]).await.unwrap(), 0);
                // Both addresses reach the same receive loop. Keep the first
                // receiver-side candidate open while the winner submits data.
                release_proxy.await.unwrap();
                assert_closed_without_reply(&mut back).await;
            };
            let connect = async {
                let mut sockets = connect_raw_tcp_candidates(
                    &[delayed_addr, ready_addr],
                    token,
                    streams,
                    deadline,
                )
                .await
                .unwrap();
                assert_eq!(sockets.len(), usize::from(streams));
                for socket in &mut sockets {
                    assert_eq!(socket.peer_addr().unwrap(), ready_addr);
                    socket.write_all(b"payload").await.unwrap();
                    socket.shutdown().await.unwrap();
                }
                measured.send(()).unwrap();
            };
            let (result, (), ()) = timeout(SETUP, async {
                tokio::join!(receiver, hold_first_reply, connect)
            })
            .await
            .unwrap();
            result.unwrap();
            assert_eq!(
                run.received_bytes.load(Ordering::Relaxed),
                7 * u64::from(streams)
            );
            assert_eq!(run.open_streams.load(Ordering::Relaxed), 0);
        }
    }

    #[tokio::test]
    async fn uncommitted_raw_tcp_candidate_is_closed_on_deadline_or_cancel() {
        for cancel in [false, true] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let token = [7; 16];
            let run = ReceiverRun::new(token, 1);
            let deadline = Instant::now() + Duration::from_secs(1);
            let probe = async {
                let mut socket = probe_raw_tcp(addr, token).await.unwrap();
                assert_eq!(run.open_streams.load(Ordering::Relaxed), 0);
                if cancel {
                    run.cancel.cancel();
                }
                assert_closed_without_reply(&mut socket).await;
            };
            let (result, ()) =
                tokio::join!(serve_tcp_continuous(listener, run.clone(), deadline), probe);
            if cancel {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            }
            assert_eq!(run.received_bytes.load(Ordering::Relaxed), 0);
        }
    }

    #[tokio::test]
    async fn raw_tcp_unreachable_port_returns_clear_diagnostic_detail() {
        // Case 1: relay-only session with no observed direct IP candidates.
        let relay_only = connect_raw_tcp_candidates(&[], [7u8; 16], 1, Instant::now() + SETUP)
            .await
            .expect_err("empty candidates must fail");
        assert!(relay_only.contains("仅中继路径"), "got: {relay_only}");

        // Case 2: unreachable / closed local TCP port returns concrete diagnostic detail.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);
        let refused =
            connect_raw_tcp_candidates(&[closed_addr], [9u8; 16], 1, Instant::now() + SETUP)
                .await
                .expect_err("closed port must fail");
        assert!(refused.contains("不可达"), "got: {refused}");
        assert!(refused.contains(&closed_addr.to_string()), "got: {refused}");
    }

    #[tokio::test]
    async fn setup_cancellation_and_worker_error_propagation() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let raced = race_cancel(&cancel, std::future::pending::<Result<(), ()>>())
            .await
            .unwrap();
        assert!(raced.is_none(), "setup must cancel promptly");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "setup cancel should not wait for transport timeout"
        );

        let mut guard = SenderGuard::new(CancellationToken::new());
        guard
            .tasks
            .spawn(async { Err("stream reset during throughput".into()) });
        guard.tasks.spawn(async { Ok(()) });
        let worker_err = guard
            .stop_and_drain()
            .await
            .expect_err("worker failure must propagate instead of being dropped");
        assert!(worker_err.contains("stream reset"), "got: {worker_err}");
    }
}

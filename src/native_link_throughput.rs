//! Continuous dual-mode throughput measurements on an authenticated member session:
//! - Real paired `BusinessChannel` (`Channel1` / `Channel4`), surviving path upgrades/fallbacks
//! - Ephemeral OS `TcpStream` physical baseline (`RawTcp1` / `RawTcp4`)

pub use miocube_types::links::LinkThroughputMode;

use std::{
    collections::{BTreeMap, BTreeSet},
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
use futures_util::{StreamExt, future::try_join_all, stream::FuturesUnordered};
use iroh::{
    EndpointAddr, EndpointId, TransportAddr,
    endpoint::{
        LocalTransportAddr, MemberConnection, MemberStream, RecvStream, SendStream, StreamControl,
    },
};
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
    native_client::NativeClient,
    native_member_links::{
        path_details_snapshot_with_interfaces, path_stats_detail,
        path_transport_detail_with_interfaces,
    },
    native_member_services::{MemberService, ServiceTransport},
    native_network::member_fusion_attempt_id,
    path_selection::MemberPathKind,
    resources::ResourceEndpoint,
    tcp_transport::TcpTransport,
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
const OK: u8 = 0;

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
    pub path_kind: Option<MemberPathKind>,
    pub rtt: Option<Duration>,
    pub lost_packets_delta: u64,
    pub path_switches: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkThroughputResult {
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub path_kind: Option<MemberPathKind>,
    /// RTT of the selected member path (or control path for raw TCP).
    pub rtt: Option<Duration>,
    pub lost_packets_delta: u64,
    pub path_switches: u32,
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

struct Slot<'a> {
    probes: &'a Probes,
    peer: EndpointId,
}

impl Drop for Slot<'_> {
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

    fn claim_outgoing(&self, peer: EndpointId, cancel: CancellationToken) -> Option<Slot<'_>> {
        use std::collections::btree_map::Entry;
        match self.active.lock().unwrap().entry(peer) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                slot.insert(PeerSlot::Outgoing { cancel });
                Some(Slot { probes: self, peer })
            }
        }
    }

    fn claim_incoming(&self, peer: EndpointId, run: Arc<ReceiverRun>) -> Option<Slot<'_>> {
        use std::collections::btree_map::Entry;
        match self.active.lock().unwrap().entry(peer) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                slot.insert(PeerSlot::Incoming { run });
                Some(Slot { probes: self, peer })
            }
        }
    }

    pub(crate) fn stop_outgoing(&self, peer: EndpointId) -> bool {
        if let Some(PeerSlot::Outgoing { cancel }) = self.active.lock().unwrap().get(&peer) {
            cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Handle the control stream (`MemberService::LinkThroughput`) for both
    /// real paired `BusinessChannel` probes and ephemeral OS `TcpStream` probes.
    pub(crate) async fn serve(
        &self,
        connection: &MemberConnection,
        resources: &ResourceEndpoint,
        mut stream: MemberStream,
    ) {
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
        let Some(slot) = self.claim_incoming(peer, run.clone()) else {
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
                let streams = request.mode.streams();
                Some(tokio::spawn(async move {
                    let _ = serve_tcp_continuous(listener, token, streams, run_for_tcp).await;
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
    last_stats: iroh::endpoint::PathStats,
}

struct PathTracker {
    start_selected_path_id: Option<String>,
    last_selected_path_id: Option<String>,
    start_stats_by_id: BTreeMap<String, iroh::endpoint::PathStats>,
    seen_paths: BTreeMap<String, SeenPath>,
    start_paths_json: Vec<serde_json::Value>,
    path_switches: u32,
}

impl PathTracker {
    fn capture(
        connection: &MemberConnection,
        classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
        interfaces: &iroh::address_scope::InterfaceState,
    ) -> (Self, Option<MemberPathKind>, Option<Duration>) {
        let paths = connection.paths();
        let selected = paths.iter().find(|p| p.is_selected());
        let selected_id = selected.as_ref().map(|p| p.id().to_string());
        let mut start_stats_by_id = BTreeMap::new();
        let mut seen_paths = BTreeMap::new();
        for p in paths.iter() {
            let id = p.id().to_string();
            let stats = p.stats();
            start_stats_by_id.insert(id.clone(), stats);
            if let Some(kind) = classify(p.remote_addr()) {
                seen_paths.insert(
                    id,
                    SeenPath {
                        kind,
                        transport: path_transport_detail_with_interfaces(
                            p.remote_addr(),
                            Some(interfaces),
                        ),
                        last_stats: stats,
                    },
                );
            }
        }
        let kind = selected.as_ref().and_then(|p| classify(p.remote_addr()));
        let rtt = selected.map(|p| p.rtt());
        let start_paths_json =
            path_details_snapshot_with_interfaces(connection, classify, Some(interfaces));
        (
            Self {
                start_selected_path_id: selected_id.clone(),
                last_selected_path_id: selected_id,
                start_stats_by_id,
                seen_paths,
                start_paths_json,
                path_switches: 0,
            },
            kind,
            rtt,
        )
    }

    fn record_selected_path(&mut self, current_id: Option<String>) {
        if current_id.is_some()
            && self.last_selected_path_id.is_some()
            && current_id != self.last_selected_path_id
        {
            self.path_switches = self.path_switches.saturating_add(1);
        }
        if current_id.is_some() {
            self.last_selected_path_id = current_id;
        }
    }

    fn record_path_snapshot(
        &mut self,
        id: String,
        kind: MemberPathKind,
        transport: serde_json::Value,
        stats: iroh::endpoint::PathStats,
    ) {
        self.seen_paths.insert(
            id,
            SeenPath {
                kind,
                transport,
                last_stats: stats,
            },
        );
    }

    fn observe(
        &mut self,
        connection: &MemberConnection,
        classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
        interfaces: &iroh::address_scope::InterfaceState,
    ) -> (Option<MemberPathKind>, Option<Duration>, u64) {
        let paths = connection.paths();
        let selected = paths.iter().find(|p| p.is_selected());
        let current_id = selected.as_ref().map(|p| p.id().to_string());
        self.record_selected_path(current_id);
        let kind = selected.as_ref().and_then(|p| classify(p.remote_addr()));
        let rtt = selected.map(|p| p.rtt());
        for p in paths.iter() {
            let Some(path_kind) = classify(p.remote_addr()) else {
                continue;
            };
            self.record_path_snapshot(
                p.id().to_string(),
                path_kind,
                path_transport_detail_with_interfaces(p.remote_addr(), Some(interfaces)),
                p.stats(),
            );
        }
        let mut lost_delta = 0u64;
        for (id, seen) in &self.seen_paths {
            let start = self.start_stats_by_id.get(id);
            lost_delta = lost_delta.saturating_add(
                seen.last_stats
                    .lost_packets
                    .saturating_sub(start.map_or(0, |s| s.lost_packets)),
            );
        }
        (kind, rtt, lost_delta)
    }

    fn build_deltas(
        &self,
        selected_at_end: &BTreeSet<String>,
        present_at_end: &BTreeSet<String>,
    ) -> Vec<serde_json::Value> {
        let mut deltas = Vec::with_capacity(self.seen_paths.len());
        for (id, seen) in &self.seen_paths {
            let end = seen.last_stats;
            let start = self.start_stats_by_id.get(id);
            let delta_tx = end
                .udp_tx
                .datagrams
                .saturating_sub(start.map_or(0, |s| s.udp_tx.datagrams));
            let delta_rx = end
                .udp_rx
                .datagrams
                .saturating_sub(start.map_or(0, |s| s.udp_rx.datagrams));
            let delta_lost = end
                .lost_packets
                .saturating_sub(start.map_or(0, |s| s.lost_packets));
            let delta_congestion = end
                .congestion_events
                .saturating_sub(start.map_or(0, |s| s.congestion_events));
            let delta_spurious = end
                .spurious_congestion_events
                .saturating_sub(start.map_or(0, |s| s.spurious_congestion_events));
            let delta_pto = end
                .pto_count
                .saturating_sub(start.map_or(0, |s| s.pto_count));
            deltas.push(serde_json::json!({
                "pathId": id,
                "kind": seen.kind,
                "selectedAtEnd": selected_at_end.contains(id),
                "closedBeforeEnd": !present_at_end.contains(id),
                "transport": seen.transport,
                "deltaTxDatagrams": delta_tx,
                "deltaRxDatagrams": delta_rx,
                "deltaLostPackets": delta_lost,
                "deltaCongestionEvents": delta_congestion,
                "deltaSpuriousCongestionEvents": delta_spurious,
                "deltaPtoCount": delta_pto,
                "endStats": path_stats_detail(end),
            }));
        }
        deltas
    }

    fn finalize_deltas(
        &mut self,
        connection: &MemberConnection,
        classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
        interfaces: &iroh::address_scope::InterfaceState,
    ) -> (
        Option<String>,
        Option<usize>,
        Option<String>,
        Vec<serde_json::Value>,
        Vec<serde_json::Value>,
    ) {
        let session_id = member_fusion_attempt_id(connection).ok().map(hex::encode);
        let stable_id = Some(connection.stable_id());
        let paths = connection.paths();
        let end_selected = paths
            .iter()
            .find(|p| p.is_selected())
            .map(|p| p.id().to_string());
        let end_paths =
            path_details_snapshot_with_interfaces(connection, classify, Some(interfaces));
        let mut selected_at_end = BTreeSet::new();
        let mut present_at_end = BTreeSet::new();
        for p in paths.iter() {
            let Some(kind) = classify(p.remote_addr()) else {
                continue;
            };
            let id = p.id().to_string();
            present_at_end.insert(id.clone());
            if p.is_selected() {
                selected_at_end.insert(id.clone());
            }
            self.record_path_snapshot(
                id,
                kind,
                path_transport_detail_with_interfaces(p.remote_addr(), Some(interfaces)),
                p.stats(),
            );
        }
        let deltas = self.build_deltas(&selected_at_end, &present_at_end);
        (session_id, stable_id, end_selected, end_paths, deltas)
    }
}

fn decimal_mb_per_sec(bytes: u64, elapsed_ms: u64) -> f64 {
    if elapsed_ms == 0 {
        return 0.0;
    }
    bytes as f64 / (elapsed_ms as f64 * 1_000.0)
}

impl NativeClient {
    /// Immediately stop an active continuous throughput run for `peer`.
    /// Returns `true` if a running probe was signalled.
    pub fn stop_link_throughput(&self, peer: EndpointId) -> bool {
        self.runtime().link_probes.stop_outgoing(peer)
    }

    /// Measure one direction continuously until `stop_link_throughput(peer)` is
    /// called or the 5-minute (`LINK_THROUGHPUT_SAFETY_CAP`) safety cap elapses.
    pub async fn probe_link_throughput(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
    ) -> LinkThroughputResult {
        self.run_link_throughput(peer, mode, |_| {}).await
    }

    /// Measure one direction continuously with 1Hz receiver-side live samples
    /// until `stop_link_throughput(peer)` is called or `LINK_THROUGHPUT_SAFETY_CAP`
    /// (5 minutes) is reached.
    pub async fn run_link_throughput(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
        on_sample: impl FnMut(LinkThroughputSample) + Send,
    ) -> LinkThroughputResult {
        self.run_link_throughput_with_options(
            peer,
            mode,
            LINK_THROUGHPUT_SAFETY_CAP,
            DEFAULT_SAMPLE_INTERVAL,
            on_sample,
        )
        .await
    }

    async fn run_link_throughput_with_options(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
        max_duration: Duration,
        sample_interval: Duration,
        on_sample: impl FnMut(LinkThroughputSample) + Send,
    ) -> LinkThroughputResult {
        let treat_deadline_as_safety_cap = max_duration.as_millis() >= u128::from(MAX_DURATION_MS);
        self.run_link_throughput_inner(
            peer,
            mode,
            max_duration,
            sample_interval,
            treat_deadline_as_safety_cap,
            on_sample,
        )
        .await
    }

    async fn run_link_throughput_inner(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
        max_duration: Duration,
        sample_interval: Duration,
        safety_cap_hit_is_cap: bool,
        mut on_sample: impl FnMut(LinkThroughputSample) + Send,
    ) -> LinkThroughputResult {
        use LinkThroughputFailure as Failure;
        let runtime = self.runtime();
        let mut result = LinkThroughputResult {
            mode,
            streams: mode.streams(),
            bytes: 0,
            elapsed_ms: 0,
            mb_per_sec: 0.0,
            mbps: 0.0,
            path_kind: None,
            rtt: None,
            lost_packets_delta: 0,
            path_switches: 0,
            stop_reason: LinkThroughputStopReason::Failed,
            failure: None,
            detail: None,
        };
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
        let mut diag_conn: Option<MemberConnection> = None;
        let mut tracker: Option<PathTracker> = None;

        let outcome: Result<(u64, u64, LinkThroughputStopReason), (Failure, Option<String>)> = async {
            runtime
                .require_ready()
                .map_err(|_| (Failure::NotConnected, Some("本地节点尚未就绪".into())))?;
            let cancel = CancellationToken::new();
            let _slot = runtime
                .link_probes
                .claim_outgoing(peer, cancel.clone())
                .ok_or((Failure::Busy, Some("该对端已有测速进行中".into())))?;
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
                return Ok((0, 0, LinkThroughputStopReason::ManualStop));
            };

            let (captured, kind, rtt) = PathTracker::capture(&connection, &classify, &interfaces);
            tracker = Some(captured);
            diag_conn = Some(connection.clone());
            result.rtt = rtt;
            result.path_kind = if mode.is_raw_tcp() {
                Some(MemberPathKind::Direct)
            } else {
                kind
            };

            let session_id = member_fusion_attempt_id(&connection).ok().map(hex::encode);
            let stable_id = connection.stable_id();

            let Some(mut control) = race_cancel(
                &cancel,
                timeout(SETUP, MemberService::LinkThroughput.open(&connection)),
            )
            .await
            .map_err(|_| (Failure::TimedOut, Some("打开测速控制流超时".into())))?
            .transpose()
            .map_err(|_| (Failure::PeerUnavailable, Some("无法打开测速控制流".into())))?
            else {
                return Ok((0, 0, LinkThroughputStopReason::ManualStop));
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
                return Ok((0, 0, LinkThroughputStopReason::ManualStop));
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
                return Ok((0, 0, LinkThroughputStopReason::ManualStop));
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
                        return Ok((0, 0, LinkThroughputStopReason::ManualStop));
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
                        return Ok((0, 0, LinkThroughputStopReason::ManualStop));
                    };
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
            let mut prev_bytes = 0u64;
            let mut prev_elapsed_ms = 0u64;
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
            let summary = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled(), if summary_deadline.is_none() => {
                        stop_reason = LinkThroughputStopReason::ManualStop;
                        let _ = senders.stop_and_drain().await;
                        let _ = timeout(SETUP, write_msg(ctrl_send, &ControlCommand::Stop)).await;
                        let _ = ctrl_send.finish();
                        summary_deadline = Some(Instant::now() + request.sample_interval() + SETUP);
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
                        summary_deadline = Some(Instant::now() + request.sample_interval() + SETUP);
                    }
                    worker = senders.join_next(), if summary_deadline.is_none() && !senders.is_empty() => {
                        match worker {
                            Some(Ok(Ok(()))) | None => {}
                            Some(Ok(Err(detail))) => return Err(worker_failure(detail)),
                            Some(Err(join_err)) => return Err(worker_failure(format!("任务异常终止：{join_err}"))),
                        }
                    }
                    event = timeout(request.sample_interval() + SETUP, ctrl_reader.read::<ControlEvent>(ctrl_recv)) => {
                        match event {
                            Ok(Ok(ControlEvent::Tick { received_bytes, elapsed_ms })) => {
                                if received_bytes < prev_bytes || elapsed_ms < prev_elapsed_ms {
                                    continue;
                                }
                                let interval_bytes = received_bytes - prev_bytes;
                                let interval_ms = elapsed_ms.saturating_sub(prev_elapsed_ms).max(1);
                                prev_bytes = received_bytes;
                                prev_elapsed_ms = elapsed_ms;

                                let (obs_kind, obs_rtt, obs_lost) = tracker
                                    .as_mut()
                                    .map(|t| t.observe(&connection, &classify, &interfaces))
                                    .unwrap_or((None, None, 0));
                                let path_kind = if mode.is_raw_tcp() {
                                    Some(MemberPathKind::Direct)
                                } else {
                                    obs_kind
                                };
                                let switches = tracker.as_ref().map_or(0, |t| t.path_switches);
                                let mb_per_sec = decimal_mb_per_sec(interval_bytes, interval_ms);
                                let mbps = mb_per_sec * 8.0;
                                let avg_mb_per_sec = decimal_mb_per_sec(received_bytes, elapsed_ms);
                                let avg_mbps = avg_mb_per_sec * 8.0;

                                result.path_kind = path_kind;
                                result.rtt = obs_rtt;
                                result.lost_packets_delta = obs_lost;
                                result.path_switches = switches;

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
                                    path_kind,
                                    rtt: obs_rtt,
                                    lost_packets_delta: obs_lost,
                                    path_switches: switches,
                                };
                                emit_link(serde_json::json!({
                                    "event": "link-throughput-sample",
                                    "peer": peer,
                                    "sessionId": session_id,
                                    "stableId": stable_id,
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
                                        "pathKind": path_kind,
                                        "rttUs": obs_rtt.map(|r| r.as_micros() as u64),
                                        "deltaLostPackets": obs_lost,
                                        "pathSwitches": switches,
                                    },
                                }));
                                on_sample(sample);
                            }
                            Ok(Ok(ControlEvent::Summary { received_bytes, elapsed_ms })) => {
                                let actual = (received_bytes, elapsed_ms);
                                if valid_final_sample(actual, (prev_bytes, prev_elapsed_ms)) {
                                    break Ok(actual);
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
                Ok((bytes, elapsed_ms)) => {
                    if let Err(detail) = senders.stop_and_drain().await
                        && stop_reason != LinkThroughputStopReason::ManualStop
                    {
                        return Err(worker_failure(detail));
                    }
                    control_pending.0 = None;
                    Ok((bytes, elapsed_ms, stop_reason))
                }
                Err((_, detail)) if stop_reason == LinkThroughputStopReason::ManualStop => {
                    result.detail = Some(format!("已手动停止，最终结果未确认：{detail}"));
                    Ok((prev_bytes, prev_elapsed_ms, stop_reason))
                }
                Err((failure, detail)) => Err((failure, Some(detail.into()))),
            }
        }
        .await;

        if let (Some(connection), Some(tracker)) = (diag_conn.as_ref(), tracker.as_mut()) {
            let (obs_kind, obs_rtt, obs_lost) = tracker.observe(connection, &classify, &interfaces);
            if !mode.is_raw_tcp() && obs_kind.is_some() {
                result.path_kind = obs_kind;
            }
            if obs_rtt.is_some() {
                result.rtt = obs_rtt;
            }
            result.lost_packets_delta = obs_lost;
            result.path_switches = tracker.path_switches;
        }

        match outcome {
            Ok((bytes, elapsed_ms, stop_reason)) => {
                if mode.is_raw_tcp() {
                    result.path_kind = Some(MemberPathKind::Direct);
                }
                result.bytes = bytes;
                result.elapsed_ms = elapsed_ms.max(1);
                result.mb_per_sec = decimal_mb_per_sec(bytes, result.elapsed_ms);
                result.mbps = result.mb_per_sec * 8.0;
                result.stop_reason = stop_reason;
            }
            Err((failure, detail)) => {
                result.failure = Some(failure);
                result.detail = detail;
                result.stop_reason = LinkThroughputStopReason::Failed;
            }
        }

        let (session_id, stable_id, end_selected_path_id, end_paths_json, path_deltas) =
            if let (Some(connection), Some(tracker)) = (diag_conn.as_ref(), tracker.as_mut()) {
                tracker.finalize_deltas(connection, &classify, &interfaces)
            } else {
                (None, None, None, Vec::new(), Vec::new())
            };

        emit_link(serde_json::json!({
            "event": "link-throughput",
            "result": if result.failure.is_none() { "ok" } else { "failed" },
            "peer": peer,
            "sessionId": session_id,
            "stableId": stable_id,
            "detail": {
                "mode": mode.as_str(),
                "streams": result.streams,
                "bytes": result.bytes,
                "elapsedMs": result.elapsed_ms,
                "mbPerSec": (result.mb_per_sec * 100.0).round() / 100.0,
                "mbps": (result.mbps * 100.0).round() / 100.0,
                "pathKind": result.path_kind,
                "rttUs": result.rtt.map(|rtt| rtt.as_micros() as u64),
                "deltaLostPackets": result.lost_packets_delta,
                "pathSwitches": result.path_switches,
                "stopReason": result.stop_reason.as_str(),
                "failure": result.failure.map(LinkThroughputFailure::as_str),
                "failureDetail": result.detail,
                "startSelectedPathId": tracker.as_ref().and_then(|t| t.start_selected_path_id.clone()),
                "endSelectedPathId": end_selected_path_id,
                "startPaths": tracker.as_ref().map(|t| t.start_paths_json.clone()).unwrap_or_default(),
                "endPaths": end_paths_json,
                "pathDeltas": path_deltas,
            },
        }));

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
    connect_raw_tcp_candidates(&candidate_addrs, token, streams).await
}

async fn confirm_raw_tcp(
    mut socket: TcpStream,
    addr: SocketAddr,
    token: [u8; 16],
) -> Result<TcpStream, String> {
    let _ = socket.set_nodelay(true);
    socket
        .write_all(&token)
        .await
        .map_err(|error| format!("{addr} 写入握手失败：{error}"))?;
    if socket
        .read_u8()
        .await
        .map_err(|error| format!("{addr} 读取应答失败：{error}"))?
        != OK
    {
        return Err(format!("{addr} 对端拒绝了裸 TCP 测速令牌"));
    }
    Ok(socket)
}

async fn connect_raw_tcp_candidates(
    candidate_addrs: &[SocketAddr],
    token: [u8; 16],
    streams: u8,
) -> Result<Vec<TcpStream>, String> {
    if candidate_addrs.is_empty() {
        return Err("当前会话无可用直连 IP（仅中继路径），无法建立裸 TCP 基线".into());
    }
    let deadline = Instant::now() + SETUP;
    let connect = async {
        let mut errors = Vec::new();
        let mut winning = None;
        for (idx, &addr) in candidate_addrs.iter().enumerate() {
            // Different addresses can lead to the same receiver, and once a
            // receiver accepts a TCP socket its token authentication timeout
            // starts ticking immediately. Dial and confirm one candidate at a
            // time in priority order so an idle pre-connected socket is never
            // left waiting behind a silent candidate and never wastes a stream
            // slot.
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            let remaining_candidates =
                u32::try_from(candidate_addrs.len() - idx).unwrap_or(u32::MAX);
            let probe_deadline = deadline.min(now + remaining / remaining_candidates);
            let socket = match timeout_at(probe_deadline, TcpStream::connect(addr)).await {
                Ok(Ok(socket)) => socket,
                Ok(Err(error)) => {
                    errors.push(format!("{addr}: {error}"));
                    continue;
                }
                Err(_) => {
                    errors.push(format!("{addr} 建连超时"));
                    continue;
                }
            };
            match timeout_at(probe_deadline, confirm_raw_tcp(socket, addr, token)).await {
                Ok(Ok(socket)) => {
                    winning = Some((addr, socket));
                    break;
                }
                Ok(Err(error)) => errors.push(error),
                Err(_) => errors.push(format!("{addr} 等待测速应答超时")),
            }
        }
        let Some((addr, first)) = winning else {
            return Err(format!("直连裸 TCP 端口不可达（{}）", errors.join("; ")));
        };
        let mut confirmed = vec![first];
        confirmed.extend(
            try_join_all((1..streams).map(|_| async {
                let socket = TcpStream::connect(addr)
                    .await
                    .map_err(|error| format!("{addr}: {error}"))?;
                confirm_raw_tcp(socket, addr, token).await
            }))
            .await?,
        );
        Ok(confirmed)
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
    let paths = path_ips.iter().filter_map(|path| match path.local_addr() {
        LocalTransportAddr::Ip(ip) => *ip,
        LocalTransportAddr::Custom(Some(addr)) => {
            TcpTransport::socket_addr(addr).ok().map(|a| a.ip())
        }
        _ => None,
    });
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
        let remote = match path.remote_addr() {
            TransportAddr::Ip(addr) => *addr,
            TransportAddr::Custom(addr) => match TcpTransport::socket_addr(addr) {
                Ok(addr) => addr,
                Err(_) => continue,
            },
            _ => continue,
        };
        let ip = remote.ip().to_canonical();
        let address = SocketAddr::new(ip, port);
        if (iroh::address_scope::is_advertisable_ip(ip) || ip.is_loopback())
            && !candidates.iter().any(|&(addr, _, _)| addr == address)
        {
            candidates.push((address, path.is_selected(), local_direct_ips.contains(&ip)));
        }
    }
    candidates.sort_by_key(|&(addr, selected, advertised)| {
        (
            !selected,
            !advertised,
            iroh::address_scope::socket_addr_scope_rank(addr, interfaces, None),
        )
    });
    candidates
        .into_iter()
        .take(MAX_IPS)
        .map(|(addr, _, _)| addr)
        .collect()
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
    token: [u8; 16],
    streams: u8,
    run: Arc<ReceiverRun>,
) -> io::Result<()> {
    let mut handshakes = FuturesUnordered::new();
    let mut drains = FuturesUnordered::new();
    for _ in 0..streams {
        let socket = loop {
            tokio::select! {
                biased;
                _ = run.cancel.cancelled() => return Ok(()),
                finished = drains.next(), if !drains.is_empty() => {
                    let _ = finished;
                }
                candidate = handshakes.next(), if !handshakes.is_empty() => {
                    if let Some(Ok(socket)) = candidate {
                        break socket;
                    }
                }
                incoming = listener.accept(), if handshakes.len() < usize::from(streams) + 4 => {
                    let (mut socket, _) = incoming?;
                    handshakes.push(async move {
                        authenticate(&mut socket, token).await?;
                        Ok::<_, io::Error>(socket)
                    });
                }
            }
        };
        let run_drain = run.clone();
        drains.push(async move {
            let _guard = run_drain.enter_stream();
            let mut socket = socket;
            if socket.write_u8(OK).await.is_err() {
                return;
            }
            let _ = drain_into_run(&mut socket, &run_drain).await;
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
mod tests {
    use super::*;
    use crate::{manual_admission::AdmissionStage, resources::ResourceConfig};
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

    async fn admitted_pair() -> (tempfile::TempDir, Arc<NativeClient>, Arc<NativeClient>) {
        let temp = tempfile::tempdir().unwrap();
        let config = ResourceConfig {
            replacement: Some(Vec::new()),
            tcp_direct_disabled: true,
            lan_discovery: crate::resources::LanDiscovery::Disabled,
            port_mapping: crate::resources::PortMapping::Disabled,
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
        let _ = consumer
            .runtime()
            .resources
            .connect_member(provider.address(), Instant::now() + SETUP)
            .await
            .unwrap();
        (temp, Arc::new(consumer), Arc::new(provider))
    }

    #[tokio::test]
    async fn link_throughput_all_four_modes_emit_samples_and_respect_stop_and_mutex() {
        let (_dir, consumer, provider) = admitted_pair().await;
        let peer = provider.address().id;

        // 1. All four modes (Channel1/4 over real BusinessChannel, RawTcp1/4 over OS TcpStream)
        // emit live periodic samples and report positive receiver-side throughput.
        for mode in [
            LinkThroughputMode::Channel1,
            LinkThroughputMode::Channel4,
            LinkThroughputMode::RawTcp1,
            LinkThroughputMode::RawTcp4,
        ] {
            let mut samples = Vec::new();
            let result = consumer
                .run_link_throughput_with_options(
                    peer,
                    mode,
                    Duration::from_millis(320),
                    Duration::from_millis(80),
                    |sample| samples.push(sample),
                )
                .await;
            assert_eq!(
                result.failure, None,
                "mode={mode:?} detail={:?}",
                result.detail
            );
            assert_eq!(result.mode, mode);
            assert_eq!(result.streams, mode.streams());
            assert!(result.bytes > 0, "mode={mode:?} received 0 bytes");
            assert!(result.mb_per_sec > 0.0, "mode={mode:?} rate was 0");
            assert_eq!(result.mbps, 8.0 * result.mb_per_sec);
            assert!(
                !samples.is_empty(),
                "mode={mode:?} should emit at least one live sample"
            );
            assert_eq!(result.stop_reason, LinkThroughputStopReason::Completed);
        }

        // 2. Manual stop_link_throughput cancels a long-running continuous probe immediately.
        let stop_client = consumer.clone();
        let stop_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(260)).await;
            assert!(stop_client.stop_link_throughput(peer));
        });
        let started = Instant::now();
        let mut live_samples = Vec::new();
        let stopped = consumer
            .run_link_throughput_with_options(
                peer,
                LinkThroughputMode::Channel4,
                LINK_THROUGHPUT_SAFETY_CAP,
                Duration::from_millis(80),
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
            OK
        );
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
            .run_link_throughput_inner(
                peer,
                LinkThroughputMode::Channel1,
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
        assert!(valid_final_sample((0, 0), (0, 0)));
        assert!(valid_final_sample((128, 30), (64, 20)));
        assert!(!valid_final_sample((63, 30), (64, 20)));
        assert!(!valid_final_sample((128, 19), (64, 20)));
        assert!(!valid_final_sample((128, 0), (0, 0)));
    }

    #[tokio::test]
    async fn raw_tcp_candidate_requires_token_ack() {
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let ready = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let ready_addr = ready.local_addr().unwrap();
        let token = [7; 16];
        let silent_server = async {
            let (mut socket, _) = silent.accept().await.unwrap();
            if authenticate(&mut socket, token).await.is_ok() {
                let mut unused = [0; 1];
                assert_eq!(socket.read(&mut unused).await.unwrap(), 0);
            }
            std::future::pending::<()>().await;
        };
        let ready_server = async {
            for _ in 0..2 {
                let (mut socket, _) = ready.accept().await.unwrap();
                authenticate(&mut socket, token).await.unwrap();
                socket.write_u8(OK).await.unwrap();
            }
        };
        let connect = async {
            let sockets = connect_raw_tcp_candidates(&[silent_addr, ready_addr], token, 2)
                .await
                .unwrap();
            assert_eq!(sockets.len(), 2);
            assert!(
                sockets
                    .iter()
                    .all(|socket| socket.peer_addr().unwrap() == ready_addr)
            );
        };
        timeout(SETUP + Duration::from_secs(1), async {
            tokio::select! {
                _ = silent_server => {}
                _ = async { tokio::join!(ready_server, connect); } => {}
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn raw_tcp_unreachable_port_returns_clear_diagnostic_detail() {
        // Case 1: relay-only session with no observed direct IP candidates.
        let relay_only = connect_raw_tcp_candidates(&[], [7u8; 16], 1)
            .await
            .expect_err("empty candidates must fail");
        assert!(relay_only.contains("仅中继路径"), "got: {relay_only}");

        // Case 2: unreachable / closed local TCP port returns concrete diagnostic detail.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);
        let refused = connect_raw_tcp_candidates(&[closed_addr], [9u8; 16], 1)
            .await
            .expect_err("closed port must fail");
        assert!(refused.contains("不可达"), "got: {refused}");
        assert!(refused.contains(&closed_addr.to_string()), "got: {refused}");
    }

    #[test]
    fn path_tracker_counts_path_switches_without_aborting() {
        let mut tracker = PathTracker {
            start_selected_path_id: Some("relay-1".into()),
            last_selected_path_id: Some("relay-1".into()),
            start_stats_by_id: BTreeMap::new(),
            seen_paths: BTreeMap::new(),
            start_paths_json: Vec::new(),
            path_switches: 0,
        };
        // Same path: no switch.
        tracker.record_selected_path(Some("relay-1".into()));
        assert_eq!(tracker.path_switches, 0);
        // Upgrade relay -> direct: switch #1.
        tracker.record_selected_path(Some("direct-2".into()));
        assert_eq!(tracker.path_switches, 1);
        // Transient None observation does not drop last known path or count as switch.
        tracker.record_selected_path(None);
        assert_eq!(tracker.path_switches, 1);
        assert_eq!(tracker.last_selected_path_id.as_deref(), Some("direct-2"));
        // Fallback direct -> relay: switch #2.
        tracker.record_selected_path(Some("relay-1".into()));
        assert_eq!(tracker.path_switches, 2);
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

    #[test]
    fn path_tracker_retains_closed_start_and_midrun_paths_in_deltas() {
        let mut start_stats = iroh::endpoint::PathStats::default();
        start_stats.udp_tx.datagrams = 2;
        start_stats.udp_rx.datagrams = 1;

        let mut start_last_stats = start_stats;
        start_last_stats.udp_tx.datagrams = 12;
        start_last_stats.udp_rx.datagrams = 6;
        start_last_stats.lost_packets = 1;

        let mut mid_stats = iroh::endpoint::PathStats::default();
        mid_stats.udp_tx.datagrams = 40;
        mid_stats.udp_rx.datagrams = 20;

        let mut tracker = PathTracker {
            start_selected_path_id: Some("p-start".into()),
            last_selected_path_id: Some("p-mid".into()),
            start_stats_by_id: BTreeMap::from([("p-start".into(), start_stats)]),
            seen_paths: BTreeMap::new(),
            start_paths_json: Vec::new(),
            path_switches: 1,
        };
        tracker.record_path_snapshot(
            "p-start".into(),
            MemberPathKind::Relay,
            serde_json::json!({ "kind": "relay" }),
            start_last_stats,
        );
        tracker.record_path_snapshot(
            "p-mid".into(),
            MemberPathKind::Direct,
            serde_json::json!({ "kind": "ip" }),
            mid_stats,
        );

        let empty = BTreeSet::new();
        let deltas = tracker.build_deltas(&empty, &empty);
        assert_eq!(
            deltas.len(),
            2,
            "closed start and mid-run paths must be preserved"
        );
        let by_id: BTreeMap<&str, &serde_json::Value> = deltas
            .iter()
            .map(|entry| (entry["pathId"].as_str().unwrap(), entry))
            .collect();
        assert_eq!(by_id["p-start"]["deltaTxDatagrams"].as_u64(), Some(10));
        assert_eq!(by_id["p-start"]["deltaLostPackets"].as_u64(), Some(1));
        assert_eq!(by_id["p-start"]["closedBeforeEnd"].as_bool(), Some(true));
        assert_eq!(by_id["p-mid"]["deltaTxDatagrams"].as_u64(), Some(40));
        assert_eq!(by_id["p-mid"]["closedBeforeEnd"].as_bool(), Some(true));
    }

    #[test]
    fn receiver_run_elapsed_ms_is_monotonic_across_first_byte() {
        let run = ReceiverRun::new([1u8; 16], 1);
        assert_eq!(run.elapsed_ms(), 0);
        std::thread::sleep(Duration::from_millis(15));
        run.record_bytes(1024);
        let at_first_byte = run.elapsed_ms();
        assert!(at_first_byte >= 1);
        std::thread::sleep(Duration::from_millis(15));
        let later = run.elapsed_ms();
        assert!(
            later >= at_first_byte,
            "elapsed_ms must be monotonic ({at_first_byte} -> {later})"
        );
        // Simulate a higher watermark already reported and confirm elapsed_ms never decreases.
        run.last_elapsed_ms.store(later + 500, Ordering::Release);
        assert!(run.elapsed_ms() >= later + 500);
    }

    #[tokio::test]
    async fn raw_tcp_cancelled_before_connect_completes_returns_manual_stop_sentinel() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger.cancel();
        });
        let connected = await_raw_tcp_connect(
            &cancel,
            std::future::pending::<Result<Vec<TcpStream>, String>>(),
        )
        .await
        .expect("manual stop during hanging raw TCP connect must preserve ManualStop");
        assert!(
            connected.is_none(),
            "expected None sentinel so caller records ManualStop with diagnostic detail"
        );
    }
}

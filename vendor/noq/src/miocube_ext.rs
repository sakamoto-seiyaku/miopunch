//! MioCube's transport extensions on upstream Noq handles.

use std::{
    future::Future,
    io,
    net::SocketAddr,
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll},
};

#[cfg(feature = "miocube-test-hooks")]
use std::sync::atomic::AtomicBool;

use bytes::Bytes;
use proto::{ConnectionHandle, n0_nat_traversal};
use tokio::sync::watch;

use crate::{
    ClientConfig, ClosedStream, ConnectError, Connecting, Connection, ConnectionError, Dir,
    Duration, Endpoint, FourTuple, Instant, OpenBi, OpenPath, PathId, PathStatus, SendStream,
    Stopped, StreamId, UdpSender, VarInt, WeakConnectionHandle,
    connection::{ConnectionRef, OpenMode, normalize_network_path},
    send_stream::send_stream_stopped,
    udp_transmit,
};

impl Connection {
    /// Process-local identity for observations retained beyond connection teardown.
    /// Unlike stable_id, this cannot alias a newly allocated connection.
    pub fn observation_generation(&self) -> usize {
        self.0
            .lock_without_waking("observation_generation")
            .transmit
            .observation_generation
    }

    /// Resolve when this connection's driver has finished sending, including
    /// its closing packets. Waiting does not keep the connection alive.
    pub fn drained(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stopped = self.0.driver_stopped.clone();
        async move {
            let _ = stopped.changed().await;
        }
    }

    /// Packet counts rejected before QUIC received them or the transport sent them.
    pub fn path_filter_stats(&self) -> PathFilterStats {
        self.0
            .lock_without_waking("path_filter_stats")
            .transmit
            .path_filter_stats
    }

    /// Install a one-way path restriction on this connection. Packet admission
    /// is checked under the same lock as the QUIC connection driver, so a
    /// buffered transmit cannot escape on a newly forbidden path.
    pub fn restrict_paths(&self, permit: impl Fn(SocketAddr) -> bool + Send + Sync + 'static) {
        self.restrict_network_paths(move |path| permit(path.remote()));
    }

    /// Restrict both remote and local binding before QUIC handles or sends packets.
    /// Restrictions compose and cannot be loosened later.
    pub fn restrict_network_paths(
        &self,
        permit: impl Fn(FourTuple) -> bool + Send + Sync + 'static,
    ) {
        self.0
            .lock_and_wake("restrict_paths")
            .transmit
            .restrict(permit);
    }

    /// Gate ordinary frames separately from path validation. The callback is
    /// invoked under the connection lock and must not re-enter Connection.
    pub fn restrict_application_data_paths(
        &self,
        permit: impl Fn(FourTuple) -> bool + Send + Sync + 'static,
    ) {
        self.0
            .lock_and_wake("restrict application data paths")
            .inner
            .restrict_application_data_paths(permit);
    }

    /// Require the current binding's authenticated ACK before it can carry
    /// ordinary frames. The predicate runs under the connection lock.
    pub fn require_application_path_ack(
        &self,
        requires_ack: impl Fn(FourTuple) -> bool + Send + Sync + 'static,
    ) {
        self.0
            .lock_and_wake("require application path ack")
            .inner
            .require_application_path_ack(requires_ack);
    }

    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_suppress_path_acks(&self, id: PathId, suppressed: Arc<AtomicBool>) {
        self.0
            .lock_and_wake("test path ACK fault")
            .inner
            .test_suppress_path_acks(id, suppressed);
    }

    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_suppress_remote_acks(&self, remote: SocketAddr, suppressed: Arc<AtomicBool>) {
        self.0
            .lock_and_wake("test route ACK fault")
            .inner
            .test_suppress_remote_acks(remote, suppressed);
    }

    /// Hold just this connection's actual state while a fixture witnesses its use.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_with_state_held<T>(&self, action: impl FnOnce() -> T) -> T {
        let _state = self.0.lock_without_waking("test_with_state_held");
        action()
    }

    /// Reserve bidirectional credit for maintenance and pairing or path repair.
    /// Both shared-session peers enable this before delivering application streams.
    /// Initial and subsequent limits follow [`Self::set_max_concurrent_bi_streams`].
    /// Repeated calls do not add more credit.
    #[doc(hidden)]
    pub fn enable_bi_control_reserve(&self) {
        self.0
            .lock_and_wake("enable_bi_control_reserve")
            .inner
            .enable_bi_control_reserve();
    }

    /// Leave room for both lease maintenance and pairing on a member session.
    #[doc(hidden)]
    pub fn open_member_business(&self) -> OpenBi<'_> {
        OpenBi::new(&self.0, OpenMode::Ordinary)
    }

    /// A one-stream business leaves the same control slots as ordinary member opens.
    #[doc(hidden)]
    pub fn open_single_business(&self) -> OpenBi<'_> {
        OpenBi::new(&self.0, OpenMode::SingleBusiness)
    }

    /// Allocate a data carrier that will need a separate control stream.
    #[doc(hidden)]
    pub fn open_paired_data(&self) -> OpenBi<'_> {
        OpenBi::new(&self.0, OpenMode::PairedData)
    }

    /// Lease maintenance may use the penultimate credit but not the pairing slot.
    #[doc(hidden)]
    pub fn open_member_maintenance(&self) -> OpenBi<'_> {
        OpenBi::new(&self.0, OpenMode::Maintenance)
    }

    /// Open a tentative path while leaving one more usable path ID and remote
    /// CID. The boolean is true only if this invocation allocated the path.
    pub fn open_path_ensure_with_spare(
        &self,
        network_path: impl Into<FourTuple>,
        initial_status: PathStatus,
    ) -> (OpenPath, bool) {
        self.open_path_ensure_inner(network_path.into(), initial_status, true)
    }

    pub(crate) fn open_path_ensure_inner(
        &self,
        network_path: FourTuple,
        initial_status: PathStatus,
        keep_spare: bool,
    ) -> (OpenPath, bool) {
        let mut state = self.0.lock_and_wake("open_path");

        let network_path = match normalize_network_path(network_path, &state.inner) {
            Ok(network_path) => network_path,
            Err(err) => return (OpenPath::rejected(err), false),
        };

        let now = state.runtime.now();
        let open_res = if keep_spare {
            state
                .inner
                .open_path_ensure_with_spare(network_path, initial_status, now)
        } else {
            state
                .inner
                .open_path_ensure(network_path, initial_status, now)
        };
        match open_res {
            Ok((path_id, existed)) if existed => {
                let recv = state.open_path.get(&path_id).map(|tx| tx.subscribe());
                drop(state);
                let open = match recv {
                    Some(recv) => OpenPath::new(path_id, recv, self.0.clone()),
                    None => OpenPath::ready(path_id, self.0.clone()),
                };
                (open, false)
            }
            Ok((path_id, _)) => {
                let (tx, rx) = watch::channel(Ok(()));
                state.open_path.insert(path_id, tx);
                drop(state);
                (OpenPath::new(path_id, rx, self.0.clone()), true)
            }
            Err(err) => (OpenPath::rejected(err), false),
        }
    }

    /// Open an additional path through a registered local socket.
    ///
    /// The endpoint's I/O implementation owns the socket and must support
    /// explicit bindings. The original `open_path` remains available for
    /// ordinary default-socket paths.
    pub fn open_path_on_socket(
        &self,
        socket: crate::LocalSocketId,
        network_path: impl Into<FourTuple>,
        initial_status: PathStatus,
    ) -> std::io::Result<OpenPath> {
        self.check_local_socket(socket)?;
        Ok(self.open_path(
            network_path.into().with_local_socket(Some(socket)),
            initial_status,
        ))
    }

    /// Like `open_path_ensure`, with an explicit local socket binding.
    pub fn open_path_ensure_on_socket(
        &self,
        socket: crate::LocalSocketId,
        network_path: impl Into<FourTuple>,
        initial_status: PathStatus,
    ) -> std::io::Result<OpenPath> {
        self.check_local_socket(socket)?;
        Ok(self.open_path_ensure(
            network_path.into().with_local_socket(Some(socket)),
            initial_status,
        ))
    }

    fn check_local_socket(&self, socket: crate::LocalSocketId) -> std::io::Result<()> {
        let state = self.0.lock_without_waking("check local socket");
        if !state.transmit.sender.supports_local_socket(socket) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "local socket is not available through this sender",
            ));
        }
        Ok(())
    }

    /// Actual bindings for all protocol paths, including opening paths and
    /// abandoned paths still in their packet-draining grace period.
    pub fn network_paths(&self) -> Vec<(PathId, FourTuple)> {
        let state = self.0.lock_without_waking("network_paths");
        state
            .inner
            .paths()
            .into_iter()
            .filter_map(|id| state.inner.network_path(id).ok().map(|path| (id, path)))
            .collect()
    }

    /// Set qualified direct candidates for ordinary stream allocation.
    pub fn set_business_paths(&self, preferred: Option<PathId>, paths: &[PathId]) {
        self.0
            .lock_and_wake("set_business_paths")
            .inner
            .set_business_paths(preferred, paths);
    }

    /// Publish comparable paths and atomically split an existing business on a newly qualified path.
    #[doc(hidden)]
    pub fn set_member_business_paths(
        &self,
        preferred: Option<PathId>,
        paths: &[PathId],
        split_origin: Option<PathId>,
        new_split: Option<(PathId, PathId)>,
    ) {
        self.0
            .lock_and_wake("set_member_business_paths")
            .inner
            .set_member_business_paths(preferred, paths, split_origin, new_split);
    }

    /// Return assigned and draining business senders to the selected relay.
    #[doc(hidden)]
    pub fn return_business_to_preferred_path(&self) {
        self.0
            .lock_and_wake("return_business_to_preferred_path")
            .inner
            .return_business_to_preferred_path();
    }

    /// Whether an ordinary business lease or its draining sender still uses this path.
    pub fn business_on_path(&self, path: PathId) -> bool {
        self.0
            .lock_without_waking("business_on_path")
            .inner
            .business_on_path(path)
    }

    /// Close with the same semantics as `close`, returning any reason already
    /// set before this call acquired the connection lock.
    #[doc(hidden)]
    pub fn close_with_previous_reason(
        &self,
        error_code: VarInt,
        reason: &[u8],
    ) -> Option<ConnectionError> {
        let conn = &mut *self.0.lock_without_waking("close");
        let previous = conn.error.clone();
        conn.close(error_code, Bytes::copy_from_slice(reason), &self.0.shared);
        previous
    }

    /// Negotiated capacity for local QNT candidate advertisements.
    pub fn local_nat_traversal_address_limit(&self) -> Result<usize, n0_nat_traversal::Error> {
        self.0
            .lock_without_waking("local_nat_traversal_address_limit")
            .inner
            .local_nat_traversal_address_limit()
    }

    /// Require an explicit probe or new round for future peer announcements.
    pub fn defer_probes_for_new_nat_addresses(&self) {
        self.0
            .lock_without_waking("defer_probes_for_new_nat_addresses")
            .inner
            .defer_probes_for_new_nat_addresses();
    }

    /// Probe an IP address known locally on this original connection.
    pub fn probe_known_nat_traversal_address(
        &self,
        address: SocketAddr,
    ) -> Result<(), n0_nat_traversal::Error> {
        self.0
            .lock_and_wake("probe_known_nat_traversal_address")
            .inner
            .probe_known_nat_traversal_address(address)
    }

    /// Pause off-path IPv4 NAT traversal probe transmission on this connection.
    pub fn set_ipv4_nat_traversal_probes_paused(&self, paused: bool) {
        self.0
            .lock_and_wake("set_ipv4_nat_traversal_probes_paused")
            .inner
            .set_ipv4_nat_traversal_probes_paused(paused);
    }

    /// Pause the ordinary probe family while its enhanced round executes.
    pub fn set_nat_traversal_probes_paused(&self, ipv6: bool, paused: bool) {
        self.0
            .lock_and_wake("set_family_nat_probes_paused")
            .inner
            .set_nat_traversal_probes_paused(ipv6, paused);
    }

    /// Read the current family-specific ordinary probe pause.
    pub fn nat_traversal_probes_paused(&self, ipv6: bool) -> bool {
        self.0
            .lock_without_waking("family_nat_probes_paused")
            .inner
            .nat_traversal_probes_paused(ipv6)
    }

    /// Read actual queued or scheduled ordinary family probes.
    pub fn nat_traversal_probes_pending_for_family(&self, ipv6: bool) -> bool {
        self.0
            .lock_without_waking("family_nat_probes_pending")
            .inner
            .nat_traversal_probes_pending_for_family(ipv6)
    }

    /// Whether off-path IPv4 NAT traversal probe transmission is paused.
    pub fn ipv4_nat_traversal_probes_paused(&self) -> bool {
        self.0
            .lock_without_waking("ipv4_nat_traversal_probes_paused")
            .inner
            .ipv4_nat_traversal_probes_paused()
    }

    /// Retain one exact raw bidirectional binding while QUIC validates it.
    pub fn retain_nat_mapping(&self, binding: FourTuple) -> RetainedNatMapping {
        self.0
            .lock_and_wake("retain NAT mapping")
            .inner
            .retain_nat_mapping(binding);
        RetainedNatMapping {
            connection: self.0.clone(),
            binding,
        }
    }

    /// Gate native IPv4 mapping work independently of other families.
    pub fn set_nat_traversal_probe_gate(
        &self,
        gate: Option<Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>>,
    ) {
        self.0
            .lock_and_wake("physical reservation")
            .inner
            .set_nat_traversal_probe_gate(gate);
    }

    /// Whether native IPv4 short-probe work remains active.
    pub fn ipv4_nat_traversal_probes_pending(&self) -> bool {
        self.0
            .lock_without_waking("IPv4 probes pending")
            .inner
            .ipv4_nat_traversal_probes_pending()
    }

    /// Permit active off-path probing while preserving normal receive traffic.
    pub fn set_nat_traversal_probes_permitted(&self, permitted: bool) {
        self.0
            .lock_and_wake("set_nat_traversal_probes_permitted")
            .inner
            .set_nat_traversal_probes_permitted(permitted);
    }

    /// Retire queued probes and correlations for a completed or cancelled round.
    pub fn stop_nat_traversal_probes(&self) {
        self.0
            .lock_and_wake("stop_nat_traversal_probes")
            .inner
            .stop_nat_traversal_probes();
    }

    /// Whether off-path probes remain in this round.
    pub fn nat_traversal_probes_pending(&self) -> bool {
        self.0
            .lock_without_waking("nat_traversal_probes_pending")
            .inner
            .nat_traversal_probes_pending()
    }

    /// Whether a fresh authenticated peer path challenge is waiting for a traversal reply.
    #[doc(hidden)]
    pub fn member_response_pending(
        &self,
        max_age: Duration,
        permits: impl Fn(SocketAddr) -> bool,
    ) -> bool {
        let state = self.0.lock_without_waking("member_response_pending");
        state
            .inner
            .member_response_pending(state.runtime.now(), max_age, permits)
    }

    /// Initiate QNT on this connection, skipping peer IP paths the caller
    /// already verified or that are currently forbidden.
    pub fn initiate_nat_traversal_round_filtered(
        &self,
        should_probe: impl Fn(SocketAddr) -> bool,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        let mut conn = self.0.lock_and_wake("initiate_nat_traversal_round");
        let now = conn.runtime.now();
        conn.inner
            .initiate_nat_traversal_round_filtered(now, should_probe)
    }

    /// Start a round for one family without cancelling the other family's probes.
    pub fn initiate_nat_traversal_round_for_family(
        &self,
        ipv6: bool,
        should_probe: impl Fn(SocketAddr) -> bool,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        let mut conn = self
            .0
            .lock_and_wake("initiate_nat_traversal_round_for_family");
        let now = conn.runtime.now();
        conn.inner
            .initiate_nat_traversal_round_for_family(now, ipv6, should_probe)
    }
}

impl ConnectionRef {
    pub(crate) async fn closed(&self) -> ConnectionError {
        {
            let state = self.lock_without_waking("closed");
            if let Some(error) = state.error.as_ref() {
                return error.clone();
            }
            // Subscribe under the state lock so closure cannot race with notification.
            self.shared.closed.notified()
        }
        .await;
        self.lock_without_waking("closed")
            .error
            .as_ref()
            .expect("closed without an error")
            .clone()
    }
}

impl WeakConnectionHandle {
    /// Whether this original connection is alive and has not terminated.
    /// This lock-free check is safe inside packet/path admission callbacks.
    pub fn is_open(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|connection| !connection.shared.terminal.load(Ordering::Acquire))
    }
}

/// A retained raw binding whose QUIC validation responses may continue during probing pauses.
#[derive(Debug)]
#[must_use]
pub struct RetainedNatMapping {
    connection: ConnectionRef,
    binding: FourTuple,
}

impl Drop for RetainedNatMapping {
    fn drop(&mut self) {
        self.connection
            .lock_and_wake("release NAT mapping")
            .inner
            .release_nat_mapping(self.binding);
    }
}

impl SendStream {
    /// Mark an ordinary business stream before writing its first byte.
    /// Its owner pairs this with [`StreamControl::release_business`].
    pub fn mark_business(&self) -> Result<(), ClosedStream> {
        self.conn
            .lock_and_wake("mark_business")
            .inner
            .send_stream(self.stream)
            .mark_business()
    }

    /// Share the path allocation of another carrier of the same logical business.
    #[doc(hidden)]
    pub fn mark_business_carrier(&self, business: StreamId) -> Result<(), ClosedStream> {
        self.conn
            .lock_and_wake("mark_business_carrier")
            .inner
            .send_stream(self.stream)
            .mark_business_carrier(business)
    }

    /// Use the shared member connection's reserved control write credit.
    #[doc(hidden)]
    pub fn mark_member_control(&self) -> Result<(), ClosedStream> {
        self.conn
            .lock_and_wake("mark_member_control")
            .inner
            .mark_member_control(self.stream)
    }

    /// A scoped handle to stop or observe this stream without owning either half.
    pub fn control(&self) -> StreamControl {
        StreamControl {
            conn: self.conn.clone(),
            stream: self.stream,
            is_0rtt: self.is_0rtt,
        }
    }
}

/// A cancellation and observation handle scoped to one QUIC stream.
#[derive(Clone, Debug)]
pub struct StreamControl {
    conn: ConnectionRef,
    stream: StreamId,
    is_0rtt: bool,
}

impl StreamControl {
    /// Snapshot [`SendStream::delivery_progress`] even while a write is pending.
    pub fn delivery_progress(&self) -> Option<(u64, u64, u64)> {
        crate::send_stream::delivery_progress(&self.conn, self.stream, self.is_0rtt)
    }

    /// Configured outgoing transport-buffer capacity, in bytes.
    pub fn send_window(&self) -> u64 {
        self.conn
            .lock_without_waking("StreamControl::send_window")
            .inner
            .send_window()
    }

    /// Release the ordinary business stream's allocation when its owner ends.
    pub fn release_business(&self) {
        let mut conn = self.conn.lock_without_waking("release_business");
        if !self.is_0rtt || conn.check_0rtt().is_ok() {
            conn.inner.send_stream(self.stream).release_business();
        }
    }

    /// Wait for the enclosing transport to become unavailable.
    pub async fn connection_closed(&self) -> ConnectionError {
        self.conn.closed().await
    }

    /// Read a peer stop code if it is already visible.
    pub fn stop_code(&self) -> Option<VarInt> {
        let mut conn = self.conn.lock_without_waking("StreamControl::stop_code");
        send_stream_stopped(&mut conn, self.stream, self.is_0rtt)?
            .ok()
            .flatten()
    }

    /// Reset the sending half and stop the receiving half, if present.
    pub fn abort(&self, error_code: VarInt) {
        let (reader, writer) = {
            let mut conn = self.conn.lock_and_wake("StreamControl::abort");
            if self.is_0rtt && conn.check_0rtt().is_err() {
                conn.skip_waking();
                return;
            }
            let _ = conn.inner.send_stream(self.stream).reset(error_code);
            if self.stream.dir() == Dir::Bi {
                let _ = conn.inner.recv_stream(self.stream).stop(error_code);
            }
            (
                conn.blocked_readers.remove(&self.stream),
                conn.blocked_writers.remove(&self.stream),
            )
        };
        for waiter in reader.into_iter().chain(writer) {
            waiter.wake();
        }
    }

    /// Observe the peer's stop code or the acknowledgement of a finished send half.
    pub fn stopped(&self) -> Stopped {
        Stopped::new(&self.conn, self.stream, self.is_0rtt)
    }
}

impl Endpoint {
    /// Start a connection with optional transport-specific context for its sender.
    pub fn connect_with_sender_context(
        &self,
        config: ClientConfig,
        addr: SocketAddr,
        server_name: &str,
        context: &dyn std::any::Any,
    ) -> Result<Connecting, ConnectError> {
        self.connect_with_sender(config, addr, server_name, |socket| {
            socket.create_sender_with_context(context)
        })
    }
}

/// Per-connection transport admission, evaluated before handling inbound
/// datagrams and immediately before handing outbound packets to the sender.
type PathPermit = Box<dyn Fn(FourTuple) -> bool + Send + Sync>;

/// Packets rejected by this connection's transport path policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathFilterStats {
    /// Received datagrams rejected before QUIC processed them.
    pub denied_inbound: u64,
    /// Packets rejected before reaching the transport sender.
    pub denied_outbound: u64,
}

/// Socket-aware packet I/O and admission, accessed under the connection lock.
pub(crate) struct PathIo {
    observation_generation: usize,
    pub(crate) sender: Pin<Box<dyn UdpSender>>,
    send_buffer: Vec<u8>,
    /// At most one pending batch per physical binding, bounded by the connection's
    /// transmit work budget. A blocked carrier cannot stall the other bindings.
    buffered_transmits: Vec<BufferedTransmit>,
    path_permit: Option<PathPermit>,
    path_filter_stats: PathFilterStats,
}

struct BufferedTransmit {
    transmit: proto::SocketTransmit,
    contents: Vec<u8>,
}

impl PathIo {
    pub(crate) fn new(sender: Pin<Box<dyn UdpSender>>) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        let observation_generation = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("connection generation exhausted");
        Self {
            observation_generation,
            sender,
            send_buffer: Vec::new(),
            buffered_transmits: Vec::new(),
            path_permit: None,
            path_filter_stats: PathFilterStats::default(),
        }
    }

    fn restrict(&mut self, permit: impl Fn(FourTuple) -> bool + Send + Sync + 'static) {
        let permit: PathPermit = match self.path_permit.take() {
            Some(previous) => Box::new(move |path| previous(path) && permit(path)),
            None => Box::new(permit),
        };
        self.buffered_transmits.retain(|pending| {
            let path = pending.transmit.network_path();
            if permit(path) {
                true
            } else {
                self.sender.as_mut().cancel_pending(path);
                false
            }
        });
        self.path_permit = Some(permit);
    }

    fn path_permitted(&self, path: FourTuple) -> bool {
        self.path_permit.as_ref().is_none_or(|permit| permit(path))
    }

    pub(crate) fn cancel_pending_transmits(&mut self) {
        for pending in self.buffered_transmits.drain(..) {
            self.sender
                .as_mut()
                .cancel_pending(pending.transmit.network_path());
        }
    }

    pub(crate) fn admit_receive(&mut self, path: FourTuple) -> bool {
        let permitted = self.path_permitted(path);
        if !permitted {
            self.path_filter_stats.denied_inbound += 1;
        }
        permitted
    }

    fn transmit_permitted(&mut self, conn: &proto::Connection, t: &proto::SocketTransmit) -> bool {
        let permitted =
            self.path_permitted(t.network_path()) && conn.application_data_transmit_permitted(t);
        if !permitted {
            self.path_filter_stats.denied_outbound += 1;
        }
        permitted
    }

    pub(crate) fn drive(
        &mut self,
        conn: &mut proto::Connection,
        handle: ConnectionHandle,
        now: Instant,
        cx: &mut Context<'_>,
    ) -> io::Result<bool> {
        let mut transmits = 0;
        let mut pending_index = 0;
        // Poll each blocked binding once. Pending polls register readiness but
        // consume no datagram budget; successful retries share the same budget
        // as newly encoded packets below.
        while pending_index < self.buffered_transmits.len() {
            let pending = self.buffered_transmits.remove(pending_index);
            if !self.transmit_permitted(conn, &pending.transmit) {
                self.sender
                    .as_mut()
                    .cancel_pending(pending.transmit.network_path());
                continue;
            }
            let count = transmit_datagrams(pending.transmit.transmit());
            if count > MAX_TRANSMIT_DATAGRAMS - transmits {
                self.buffered_transmits.insert(pending_index, pending);
                return Ok(true);
            }
            match self.poll_send_transmit(handle, &pending.transmit, &pending.contents, cx) {
                Poll::Pending => {
                    self.buffered_transmits.insert(pending_index, pending);
                    pending_index += 1;
                }
                #[cfg(not(wasm_browser))]
                Poll::Ready(Err(error)) if crate::udp::is_msg_size_err(&error) => {
                    self.sender
                        .as_mut()
                        .cancel_pending(pending.transmit.network_path());
                    let failed_len = u16::try_from(
                        pending
                            .transmit
                            .transmit()
                            .segment_size
                            .unwrap_or(pending.transmit.transmit().size),
                    )
                    .unwrap_or(u16::MAX);
                    conn.on_transmit_msg_too_big(
                        now,
                        pending.transmit.network_path(),
                        failed_len,
                    );
                }
                Poll::Ready(Err(error)) => {
                    self.sender
                        .as_mut()
                        .cancel_pending(pending.transmit.network_path());
                    return Err(error);
                }
                Poll::Ready(Ok(())) => transmits += count,
            }
        }

        while transmits < MAX_TRANSMIT_DATAGRAMS
            && self.buffered_transmits.len() < MAX_TRANSMIT_DATAGRAMS
        {
            self.send_buffer.clear();
            let pending = &self.buffered_transmits;
            let sender = &self.sender;
            let max_datagrams = NonZeroUsize::new(MAX_TRANSMIT_DATAGRAMS - transmits).unwrap();
            let mut path_options = |path| {
                (!pending
                    .iter()
                    .any(|pending| pending.transmit.network_path() == path))
                .then(|| {
                    sender
                        .max_transmit_segments_on_path(path)
                        .min(MAX_TRANSMIT_SEGMENTS)
                })
            };
            let Some(t) = conn.poll_transmit_with_socket_options(
                now,
                max_datagrams,
                &mut self.send_buffer,
                &mut path_options,
            ) else {
                break;
            };
            transmits += transmit_datagrams(t.transmit());
            if !self.transmit_permitted(conn, &t) {
                continue;
            }
            // Keep ownership of the original encoded bytes across readiness
            // waits; no carrier queue or retransmission copy is introduced.
            let contents = std::mem::take(&mut self.send_buffer);
            match self.poll_send_transmit(handle, &t, &contents, cx) {
                Poll::Pending => self.buffered_transmits.push(BufferedTransmit {
                    transmit: t,
                    contents,
                }),
                #[cfg(not(wasm_browser))]
                Poll::Ready(Err(error)) if crate::udp::is_msg_size_err(&error) => {
                    let failed_len = u16::try_from(
                        t.transmit().segment_size.unwrap_or(t.transmit().size),
                    )
                    .unwrap_or(u16::MAX);
                    conn.on_transmit_msg_too_big(now, t.network_path(), failed_len);
                    self.send_buffer = contents;
                }
                Poll::Ready(Err(error)) => return Err(error),
                Poll::Ready(Ok(())) => self.send_buffer = contents,
            }
        }
        Ok(transmits >= MAX_TRANSMIT_DATAGRAMS)
    }

    fn poll_send_transmit(
        &mut self,
        handle: ConnectionHandle,
        t: &proto::SocketTransmit,
        contents: &[u8],
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let transmit = t.transmit();
        let len = transmit.size;
        if proto::packet_witness::enabled() {
            use proto::packet_witness::{Value as W, emit};
            if len <= 64 * 1024 {
                emit(
                    "before-actual-carrier-call",
                    vec![
                        ("handle", W::U64(handle.0 as u64)),
                        ("transmit_len", W::U64(len as u64)),
                        (
                            "segment_size",
                            W::U64(transmit.segment_size.unwrap_or(len) as u64),
                        ),
                        ("destination", W::Text(transmit.destination.to_string())),
                        ("ciphertext_exact", W::Bytes(contents[..len].to_vec())),
                    ],
                );
            } else {
                emit(
                    "private-transmit-bound-exceeded",
                    vec![("transmit_len", W::U64(len as u64))],
                );
            }
        }
        match self.sender.as_mut().poll_send_on_socket(
            &udp_transmit(transmit, &contents[..len]),
            t.local_socket_id(),
            cx,
        ) {
            Poll::Pending => {
                if proto::packet_witness::enabled() {
                    proto::packet_witness::emit("actual-sender-poll-pending", vec![]);
                }
                return Poll::Pending;
            }
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {
                // Iroh can suppress carrier failures; this is NOT wire-send proof.
                if proto::packet_witness::enabled() {
                    proto::packet_witness::emit("actual-sender-returned-ok", vec![]);
                }
            }
        }
        Poll::Ready(Ok(()))
    }
}

/// The maximum amount of datagrams which will be produced in a single `PathIo::drive` call
///
/// This limits the amount of CPU resources consumed by datagram generation,
/// and allows other tasks (like receiving ACKs) to run in between.
const MAX_TRANSMIT_DATAGRAMS: usize = 20;

/// The maximum amount of datagrams that are sent in a single transmit
///
/// This can be lower than the maximum platform capabilities, to avoid excessive
/// memory allocations when calling `poll_transmit()`. Benchmarks have shown
/// that numbers around 10 are a good compromise.
const MAX_TRANSMIT_SEGMENTS: NonZeroUsize = NonZeroUsize::new(10).expect("known");

fn transmit_datagrams(transmit: &proto::Transmit) -> usize {
    transmit
        .segment_size
        .map_or(1, |size| transmit.size.div_ceil(size))
}

#[cfg(all(test, feature = "rustls", any(feature = "aws-lc-rs", feature = "ring")))]
mod send_tests {
    use super::*;
    use std::{
        sync::{Mutex as StdMutex, atomic::AtomicBool},
        task::Waker,
    };

    #[derive(Debug)]
    struct ControlledSender {
        blocked: SocketAddr,
        ready: Arc<AtomicBool>,
        attempted: Arc<StdMutex<Vec<(SocketAddr, Vec<u8>, bool)>>>,
    }

    impl UdpSender for ControlledSender {
        fn poll_send(
            self: Pin<&mut Self>,
            transmit: &crate::udp::Transmit<'_>,
            _cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            let ready = transmit.destination != self.blocked || self.ready.load(Ordering::Acquire);
            self.attempted.lock().unwrap().push((
                transmit.destination,
                transmit.contents.to_vec(),
                ready,
            ));
            if ready {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }

    #[tokio::test]
    async fn observation_generation_follows_the_connection_not_the_handle() {
        let endpoint = crate::tests::endpoint_with_config(crate::TransportConfig::default());
        let remote = endpoint.local_addr().unwrap();
        let (client, server) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(endpoint.connect(remote, "localhost").unwrap(), async {
                endpoint.accept().await.unwrap().await
            })
        })
        .await
        .unwrap();
        let client = client.unwrap();
        let generation = client.observation_generation();
        assert_eq!(generation, client.clone().observation_generation());
        assert_ne!(generation, server.unwrap().observation_generation());
    }

    #[tokio::test]
    async fn pending_binding_keeps_exact_packet_without_stalling_healthy_path() {
        pending_binding(false).await;
    }

    #[tokio::test]
    async fn pending_binding_rechecks_permission_before_retry() {
        pending_binding(true).await;
    }

    async fn pending_binding(revoke: bool) {
        let mut config = crate::TransportConfig::default();
        config.max_concurrent_multipath_paths(2);
        let endpoint = crate::tests::endpoint_with_config(config);
        let remote = endpoint.local_addr().unwrap();
        let (client, server) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(endpoint.connect(remote, "localhost").unwrap(), async {
                endpoint.accept().await.unwrap().await
            })
        })
        .await
        .unwrap();
        let client = client.unwrap();
        let server = server.unwrap();
        let blocked = SocketAddr::new(
            remote.ip(),
            if remote.port() == u16::MAX {
                remote.port() - 1
            } else {
                remote.port() + 1
            },
        );
        let ready = Arc::new(AtomicBool::new(false));
        let allowed = Arc::new(AtomicBool::new(true));
        let attempted = Arc::new(StdMutex::new(Vec::new()));
        {
            // Opening a path requires the peer's CID, which can arrive after
            // the handshake. Keep the sender unchanged until it is available.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let (mut guard, blocked_path) = loop {
                let mut state = client.0.lock_and_wake("controlled send regression");
                let now = state.runtime.now();
                match state.inner.open_path(
                    FourTuple::from_remote(blocked),
                    PathStatus::Backup,
                    now,
                ) {
                    Ok(path) => break (state, path),
                    Err(proto::PathError::RemoteCidsExhausted) => {
                        drop(state);
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "peer did not provide a path CID before the deadline"
                        );
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(error) => {
                        drop(state);
                        panic!("could not open controlled path: {error}");
                    }
                }
            };
            let state = &mut *guard;
            state.transmit.sender = Box::pin(ControlledSender {
                blocked,
                ready: ready.clone(),
                attempted: attempted.clone(),
            });
            let permit = allowed.clone();
            state
                .transmit
                .restrict(move |path| path.remote() != blocked || permit.load(Ordering::Acquire));
            state.inner.ping_path(PathId::ZERO).unwrap();
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            state.drive_transmit(&mut cx).unwrap();
            assert_eq!(state.transmit.buffered_transmits.len(), 1);
            assert!(
                attempted
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(destination, _, sent)| *destination == remote && *sent),
                "the healthy path advances while the other binding is pending"
            );
            let original = state.transmit.buffered_transmits[0].contents.clone();
            for _ in 0..MAX_TRANSMIT_DATAGRAMS * 2 {
                state.inner.ping_path(blocked_path).unwrap();
                state.drive_transmit(&mut cx).unwrap();
                assert_eq!(
                    state.transmit.buffered_transmits.len(),
                    1,
                    "a blocked binding does not accumulate encoded packets"
                );
            }
            let before = attempted.lock().unwrap().len();
            ready.store(true, Ordering::Release);
            if revoke {
                allowed.store(false, Ordering::Release);
            }
            state.drive_transmit(&mut cx).unwrap();
            let attempts = attempted.lock().unwrap();
            if revoke {
                assert!(
                    !attempts[before..]
                        .iter()
                        .any(|(destination, _, _)| *destination == blocked),
                    "permission is rechecked before calling the carrier"
                );
                assert!(
                    state
                        .transmit
                        .buffered_transmits
                        .iter()
                        .all(|pending| pending.transmit.network_path().remote() != blocked)
                );
            } else {
                assert!(
                    attempts[before..]
                        .iter()
                        .any(|(destination, contents, sent)| *destination == blocked
                            && *sent
                            && *contents == original),
                    "capacity returns the original encoded packet, without a loss timeout or reconstruction"
                );
            }
        }
        client.close(0u32.into(), b"fixture ended");
        server.close(0u32.into(), b"fixture ended");
    }
}

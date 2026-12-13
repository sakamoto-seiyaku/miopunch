use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use core::{convert::TryFrom, mem};

use tracing::{debug, trace};

use super::{
    ClosedStream, PendingStreamsQueue, Recv, Retransmits, Send, SendState, ShouldTransmit,
    StreamEvent, StreamHalf,
};
use crate::{
    Dir, FxHashMap, FxHashSet, MAX_STREAM_COUNT, PathId, Side, StreamId, TransportError, VarInt,
    connection::{PacketBuilder, stats::FrameStats},
    frame::{self, FrameStruct},
    hash_map,
    transport_parameters::TransportParameters,
};

/// Independent of the QUIC send-half lifetime, which may end on a half-close.
#[derive(Debug)]
struct BusinessRoute {
    opened: u64,
    path: Option<PathId>,
    carriers: Vec<StreamId>,
}

pub(super) const MEMBER_CONTROL_BYTES: u64 = 64 * 1024;
const MEMBER_CONTROL_STREAM_BYTES: u64 = 4 * 1024;
/// Maintenance may take the penultimate credit; pairing or repair may take the last.
pub(super) const BI_CONTROL_SLOTS: u64 = 2;

/// Wrapper around `Recv` that facilitates reusing `Recv` instances
#[derive(Debug)]
pub(super) enum StreamRecv {
    /// A `Recv` that is ready to be opened
    Free(Box<Recv>),
    /// A `Recv` that has been opened
    Open(Box<Recv>),
}

impl StreamRecv {
    /// Returns a reference to the inner `Recv` if the stream is open
    pub(super) fn as_open_recv(&self) -> Option<&Recv> {
        match self {
            Self::Open(r) => Some(r),
            _ => None,
        }
    }

    // Returns a mutable reference to the inner `Recv` if the stream is open
    pub(super) fn as_open_recv_mut(&mut self) -> Option<&mut Recv> {
        match self {
            Self::Open(r) => Some(r),
            _ => None,
        }
    }

    // Returns the inner `Recv`
    pub(super) fn into_inner(self) -> Box<Recv> {
        match self {
            Self::Free(r) | Self::Open(r) => r,
        }
    }

    // Reinitialize the stream so the inner `Recv` can be reused
    pub(super) fn free(self, initial_max_data: u64) -> Self {
        match self {
            Self::Free(_) => unreachable!("Self::Free on reinit()"),
            Self::Open(mut recv) => {
                recv.reinit(initial_max_data);
                Self::Free(recv)
            }
        }
    }
}

#[allow(unreachable_pub)] // fuzzing only
pub struct StreamsState {
    pub(super) side: Side,
    // Set of streams that are currently open, or could be immediately opened by the peer
    pub(super) send: FxHashMap<StreamId, Option<Box<Send>>>,
    pub(super) recv: FxHashMap<StreamId, Option<StreamRecv>>,
    pub(super) free_recv: Vec<StreamRecv>,
    pub(super) next: [u64; 2],
    /// Maximum number of locally-initiated streams that may be opened over the lifetime of the
    /// connection so far, per direction
    pub(super) max: [u64; 2],
    /// Maximum number of remotely-initiated streams that may be opened.
    ///
    /// This is over the lifetime of the connection so far, per direction.
    pub(super) max_remote: [u64; 2],
    /// Value of `max_remote` most recently transmitted to the peer in a `MAX_STREAMS` frame
    sent_max_remote: [u64; 2],
    /// Number of streams the peer may open and which aren't fully closed.
    pub(super) allocated_remote_count: [u64; 2],
    /// Target window including any control slots. May be smaller than
    /// `allocated_remote_count` because advertised credit cannot be withdrawn.
    max_concurrent_remote_count: [u64; 2],
    /// Whether `max_concurrent_remote_count` has ever changed
    flow_control_adjusted: bool,
    /// Explicit shared-session policy: application streams leave control credit.
    pub(super) bi_control_reserve: bool,
    /// Includes placeholders and halves still waiting for FIN/reset.
    pub(super) local_bi_halves: u64,
    /// Local data carriers that may still need a separate control stream.
    pub(super) paired_data: FxHashSet<StreamId>,
    /// Lowest remotely-initiated stream index that haven't actually been opened by the peer
    pub(super) next_remote: [u64; 2],
    /// Whether the remote opened streams which are not yet reported to the application.
    ///
    /// Per directionality.
    opened: [bool; 2],
    // Next to report to the application, once opened
    pub(super) next_reported_remote: [u64; 2],
    /// Number of outbound streams
    ///
    /// This differs from `self.send.len()` in that it does not include streams that the peer is
    /// permitted to open but which have not yet been opened.
    pub(super) send_streams: usize,
    /// Streams with outgoing data queued, sorted by priority
    pub(super) pending: PendingStreamsQueue,
    /// Each live carrier maps to its logical business's first carrier ID.
    business_streams: FxHashMap<StreamId, StreamId>,
    business_routes: FxHashMap<StreamId, BusinessRoute>,
    next_business_order: u64,
    /// Live business leases per path; draining send halves do not occupy a lease.
    business_occupancy: FxHashMap<PathId, usize>,
    business_paths: Vec<PathId>,
    preferred_path: Option<PathId>,

    pub(super) events: VecDeque<StreamEvent>,
    /// Streams blocked on connection-level flow control or stream window space
    ///
    /// Streams are only added to this list when a write fails.
    pub(super) connection_blocked: Vec<StreamId>,
    /// Connection-level flow control budget dictated by the peer
    pub(super) max_data: u64,
    /// The initial receive window
    receive_window: u64,
    /// Limit on incoming data, which is transmitted through `MAX_DATA` frames
    local_max_data: u64,
    /// The last value of `MAX_DATA` which had been queued for transmission in
    /// an outgoing `MAX_DATA` frame
    sent_max_data: VarInt,
    /// Sum of current offsets of all send streams.
    pub(super) data_sent: u64,
    /// Sum of end offsets of all receive streams. Includes gaps, so it's an upper bound.
    data_recvd: u64,
    /// Total quantity of unacknowledged outgoing data
    pub(super) unacked_data: u64,
    pub(super) unacked_member_control: u64,
    pub(super) control_sent: u64,
    pub(super) peer_control_consumed: u64,
    pub(super) control_arrived: u64,
    pub(super) control_consumed: u64,
    control_credit_dirty: bool,
    /// Configured upper bound for `unacked_data`.
    ///
    /// Note this may be less than `unacked_data` if the user has set a new value.
    pub(super) send_window: u64,
    /// Configured upper bound for how much unacked data the peer can send us per stream
    pub(super) stream_receive_window: u64,

    // Pertinent state from the TransportParameters supplied by the peer
    initial_max_stream_data_uni: VarInt,
    initial_max_stream_data_bidi_local: VarInt,
    initial_max_stream_data_bidi_remote: VarInt,

    /// The shrink to be applied to local_max_data when receive_window is shrunk
    receive_window_shrink_debt: u64,
    /// Whether the locally-initiated stream limit has been hit, per direction
    pub(super) streams_blocked: [bool; 2],

    /// Whether streams are interleaved by default.
    /// [`TransportConfig::send_fairness`] sets this default. [`SendStream::set_incremental`]
    /// overrides it for an individual stream and describes how interleaving works within a
    /// priority group.
    ///
    /// [`TransportConfig::send_fairness`]: crate::TransportConfig::send_fairness
    /// [`SendStream::set_incremental`]: crate::SendStream::set_incremental
    pub(super) default_incremental: bool,
}

impl StreamsState {
    pub(crate) fn send_window(&self) -> u64 {
        self.send_window
    }

    #[allow(unreachable_pub)] // fuzzing only
    pub fn new(
        side: Side,
        max_remote_uni: VarInt,
        max_remote_bi: VarInt,
        send_window: u64,
        receive_window: VarInt,
        stream_receive_window: VarInt,
        default_incremental: bool,
    ) -> Self {
        Self {
            side,
            send: FxHashMap::default(),
            recv: FxHashMap::default(),
            free_recv: Vec::new(),
            next: [0, 0],
            max: [0, 0],
            max_remote: [max_remote_bi.into(), max_remote_uni.into()],
            sent_max_remote: [max_remote_bi.into(), max_remote_uni.into()],
            allocated_remote_count: [max_remote_bi.into(), max_remote_uni.into()],
            max_concurrent_remote_count: [max_remote_bi.into(), max_remote_uni.into()],
            flow_control_adjusted: false,
            bi_control_reserve: false,
            local_bi_halves: 0,
            paired_data: FxHashSet::default(),
            next_remote: [0, 0],
            opened: [false, false],
            next_reported_remote: [0, 0],
            send_streams: 0,
            pending: PendingStreamsQueue::default(),
            business_streams: FxHashMap::default(),
            business_routes: FxHashMap::default(),
            next_business_order: 0,
            business_occupancy: FxHashMap::default(),
            business_paths: Vec::new(),
            preferred_path: None,
            events: VecDeque::new(),
            connection_blocked: Vec::new(),
            max_data: 0,
            receive_window: receive_window.into(),
            local_max_data: receive_window.into(),
            sent_max_data: receive_window,
            data_sent: 0,
            data_recvd: 0,
            unacked_data: 0,
            unacked_member_control: 0,
            control_sent: 0,
            peer_control_consumed: 0,
            control_arrived: 0,
            control_consumed: 0,
            control_credit_dirty: false,
            send_window,
            stream_receive_window: stream_receive_window.into(),
            initial_max_stream_data_uni: 0u32.into(),
            initial_max_stream_data_bidi_local: 0u32.into(),
            initial_max_stream_data_bidi_remote: 0u32.into(),
            receive_window_shrink_debt: 0,
            streams_blocked: [false, false],
            default_incremental,
        }
    }

    pub(in crate::connection) fn queue_member_control_consumed(
        &mut self,
        pending: &mut Retransmits,
    ) {
        if self.control_credit_dirty {
            self.control_credit_dirty = false;
            // Preserve the existing frame encoding; obsolete data-credit operations
            // no longer participate in member streams.
            pending.member_credit.clear();
            pending.member_credit.insert(frame::MemberCredit {
                id: StreamId::new(Side::Client, Dir::Bi, 0),
                operation: frame::MemberCredit::CONTROL_CONSUMED.try_into().unwrap(),
                epoch: 0u32.into(),
                offset: self.control_consumed.try_into().unwrap(),
            });
        }
    }

    pub(in crate::connection) fn mark_member_control(
        &mut self,
        id: StreamId,
        pending: &mut Retransmits,
    ) -> Result<(), ClosedStream> {
        let max_send_data = self.max_send_data(id);
        let send = self
            .send
            .get_mut(&id)
            .ok_or(ClosedStream { _private: () })?;
        check_member_control_send(send.as_deref())?;
        let recv = self
            .recv
            .get_mut(&id)
            .ok_or(ClosedStream { _private: () })?;
        let (arrived, consumed) = mark_member_control_recv(
            recv,
            self.stream_receive_window,
            self.control_arrived - self.control_consumed,
        )?;
        // The receive check was the last fallible step.
        get_or_insert_send(max_send_data, self.default_incremental)(send).member_control = true;
        self.control_arrived += arrived;
        self.consume_member_control(consumed);
        self.queue_member_control_consumed(pending);
        Ok(())
    }

    pub(crate) fn set_params(&mut self, params: &TransportParameters) {
        self.initial_max_stream_data_uni = params.initial_max_stream_data_uni;
        self.initial_max_stream_data_bidi_local = params.initial_max_stream_data_bidi_local;
        self.initial_max_stream_data_bidi_remote = params.initial_max_stream_data_bidi_remote;
        self.max[Dir::Bi as usize] = params.initial_max_streams_bidi.into();
        self.max[Dir::Uni as usize] = params.initial_max_streams_uni.into();
        self.received_max_data(params.initial_max_data);
        for (&id, slot) in self.send.iter_mut() {
            if id.initiator() != self.side
                && id.dir() == Dir::Bi
                && let Some(s) = slot.as_mut()
            {
                s.max_data = params.initial_max_stream_data_bidi_local.into();
            }
        }
    }

    /// Ensure we have space for at least a full flow control window of remotely-initiated streams
    /// to be open, and notify the peer if the window has moved
    fn ensure_remote_streams(&mut self, dir: Dir) {
        let i = dir as usize;
        // MAX_STREAMS limits cumulative IDs, not just the concurrent window.
        let new_count = self.max_concurrent_remote_count[i]
            .saturating_sub(self.allocated_remote_count[i])
            .min(MAX_STREAM_COUNT.saturating_sub(self.max_remote[i]));
        self.allocated_remote_count[i] += new_count;
        self.max_remote[i] += new_count;
    }

    pub(crate) fn zero_rtt_rejected(&mut self) {
        // Revert to initial state for outgoing streams
        for dir in Dir::iter() {
            for i in 0..self.next[dir as usize] {
                // We don't bother calling `stream_freed` here because we explicitly reset affected
                // counters below.
                let id = StreamId::new(self.side, dir, i);
                if let Some(mut stream) = self.send.remove(&id).unwrap() {
                    self.pending.forget(&mut stream);
                }
                self.release_business_stream(id);
                if let Dir::Bi = dir {
                    self.recv.remove(&id).unwrap();
                }
            }
            self.next[dir as usize] = 0;

            // If 0-RTT was rejected, any flow control frames we sent were lost.
            if self.flow_control_adjusted {
                // Conservative approximation of whatever we sent in transport parameters
                self.sent_max_remote[dir as usize] = 0;
            }
        }

        self.local_bi_halves = 0;
        self.paired_data.clear();
        self.send_streams = 0;
        self.data_sent = 0;
        self.connection_blocked.clear();
    }

    /// Process incoming stream frame
    ///
    /// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
    pub(crate) fn received(
        &mut self,
        frame: frame::Stream,
        payload_len: usize,
    ) -> Result<ShouldTransmit, TransportError> {
        let id = frame.id;
        self.validate_receive_id(id).inspect_err(|_e| {
            debug!("received illegal STREAM frame");
        })?;

        // Create state for this stream if the remote peer created it.
        let newly_created = self.ensure_remote(id);

        let Some(rs) = self
            .recv
            .get_mut(&id)
            .map(get_or_insert_recv(self.stream_receive_window))
        else {
            trace!("dropping frame for closed stream");
            return Ok(ShouldTransmit(false));
        };

        if !rs.is_receiving() {
            trace!("dropping frame for finished stream");
            return Ok(ShouldTransmit(false));
        }

        let control = rs.member_control;
        let new_offset = (frame.offset + frame.data.len() as u64).saturating_sub(rs.end);
        if control
            && self.control_arrived - self.control_consumed + new_offset > MEMBER_CONTROL_BYTES
        {
            return Err(TransportError::FLOW_CONTROL_ERROR(
                "member control exceeded dedicated pool",
            ));
        }
        let (new_bytes, closed) =
            rs.ingest(frame, payload_len, self.data_recvd, self.local_max_data)?;
        self.data_recvd = self.data_recvd.saturating_add(new_bytes);
        if control {
            self.control_arrived += new_bytes;
        }

        if !rs.stopped {
            // Newly opened streams are inherently readable; the app discovers them via
            // `StreamEvent::Opened` and a separate `Readable` would be redundant.
            if !newly_created {
                self.events.push_back(StreamEvent::Readable { id });
            }
            return Ok(ShouldTransmit(false));
        }

        // We don't buffer data on stopped streams, so issue flow control credit immediately
        let credit = rs.take_unread_credit();

        // Stopped streams become closed instantly on FIN, so check whether we need to clean up
        if closed {
            let rs = self.recv.remove(&id).flatten().unwrap();
            self.stream_recv_freed(id, rs);
        }

        let control_update = control && self.consume_member_control(credit);
        Ok(ShouldTransmit(
            self.add_read_credits(credit).0 || control_update,
        ))
    }

    /// Process incoming RESET_STREAM frame
    ///
    /// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
    #[allow(unreachable_pub)] // fuzzing only
    pub fn received_reset(
        &mut self,
        frame: frame::ResetStream,
    ) -> Result<ShouldTransmit, TransportError> {
        let frame::ResetStream {
            id,
            error_code,
            final_offset,
        } = frame;
        self.validate_receive_id(id).inspect_err(|_e| {
            debug!("received illegal RESET_STREAM frame");
        })?;

        // Create state for this stream if the remote peer created it.
        let newly_created = self.ensure_remote(id);

        let Some(rs) = self
            .recv
            .get_mut(&id)
            .map(get_or_insert_recv(self.stream_receive_window))
        else {
            trace!("received RESET_STREAM on closed stream");
            return Ok(ShouldTransmit(false));
        };

        let control = rs.member_control;
        let new_offset = final_offset.into_inner().saturating_sub(rs.end);
        if control
            && self.control_arrived - self.control_consumed + new_offset > MEMBER_CONTROL_BYTES
        {
            return Err(TransportError::FLOW_CONTROL_ERROR(
                "member control reset exceeded dedicated pool",
            ));
        }
        // State transition
        if !rs.reset(
            error_code,
            final_offset,
            self.data_recvd,
            self.local_max_data,
        )? {
            // Redundant reset
            return Ok(ShouldTransmit(false));
        }
        let credit = rs.take_unread_credit();
        let stopped = rs.stopped;
        if stopped {
            // Stopped streams should be disposed immediately on reset
            let rs = self.recv.remove(&id).flatten().unwrap();
            self.stream_recv_freed(id, rs);
        } else if !newly_created {
            // Newly opened streams are inherently readable; the app discovers them via
            // `StreamEvent::Opened` and a separate `Readable` would be redundant.
            self.events.push_back(StreamEvent::Readable { id });
        }

        let control_update = if control {
            self.control_arrived += new_offset;
            self.consume_member_control(credit)
        } else {
            false
        };
        // reset validated the final offset; unread credit is returned exactly once.
        self.data_recvd = self.data_recvd.saturating_add(new_offset);
        Ok(ShouldTransmit(
            (credit != 0 && self.add_read_credits(credit).0) || control_update,
        ))
    }

    /// Process incoming `STOP_SENDING` frame
    #[allow(unreachable_pub)] // fuzzing only
    pub fn received_stop_sending(&mut self, id: StreamId, error_code: VarInt) {
        // Create state for this stream if the remote peer created it.
        self.ensure_remote(id);

        let max_send_data = self.max_send_data(id);
        let Some(stream) = self
            .send
            .get_mut(&id)
            .map(get_or_insert_send(max_send_data, self.default_incremental))
        else {
            return;
        };

        if stream.try_stop(error_code) {
            self.events
                .push_back(StreamEvent::Stopped { id, error_code });
        }
    }

    pub(crate) fn reset_acked(&mut self, id: StreamId) {
        match self.send.entry(id) {
            hash_map::Entry::Vacant(_) => {}
            hash_map::Entry::Occupied(e) => {
                if let Some(SendState::ResetSent) = e.get().as_ref().map(|s| s.state) {
                    e.remove_entry();
                    self.stream_freed(id, StreamHalf::Send);
                }
            }
        }
    }

    /// Whether any stream data is queued, regardless of control frames
    pub(crate) fn can_send_stream_data(&self, path: PathId, allow_unassigned: bool) -> bool {
        self.pending.can_send(path, allow_unassigned)
    }

    /// Whether this path has assigned STREAM data, regardless of control frames.
    pub(crate) fn can_send_sticky_stream_data(&self, path: PathId) -> bool {
        self.pending.can_send(path, false)
    }

    /// Whether unassigned STREAM data is pending.
    pub(crate) fn can_send_any_stream_data(&self) -> bool {
        !self.pending.unassigned.is_empty() || !self.pending.member_control.is_empty()
    }

    /// Whether MAX_STREAM_DATA frames could be sent for stream `id`
    pub(crate) fn can_send_flow_control(&self, id: StreamId) -> bool {
        self.recv
            .get(&id)
            .and_then(|s| s.as_ref())
            .and_then(|s| s.as_open_recv())
            .is_some_and(|s| s.can_send_flow_control())
    }

    pub(in crate::connection) fn write_control_frames<'a, 'b>(
        &mut self,
        builder: &mut PacketBuilder<'a, 'b>,
        pending: &mut Retransmits,
        stats: &mut FrameStats,
    ) {
        // RESET_STREAM
        while builder.frame_space_remaining() > frame::ResetStream::SIZE_BOUND {
            let Some((id, error_code)) = pending.reset_stream.pop() else {
                break;
            };
            let Some(stream) = self.send.get_mut(&id).and_then(|s| s.as_mut()) else {
                continue;
            };
            let frame = frame::ResetStream {
                id,
                error_code,
                final_offset: VarInt::try_from(stream.offset()).expect("impossibly large offset"),
            };
            builder.write_frame(frame, stats);
        }

        // STOP_SENDING
        while builder.frame_space_remaining() > frame::StopSending::SIZE_BOUND {
            let Some(frame) = pending.stop_sending.pop() else {
                break;
            };
            // We may need to transmit STOP_SENDING even for streams whose state we have discarded,
            // because we are able to discard local state for stopped streams immediately upon
            // receiving FIN, even if the peer still has arbitrarily large amounts of data to
            // (re)transmit due to loss or unconventional sending strategy. We could fine-tune this
            // a little by dropping the frame if we specifically know the stream's been reset by the
            // peer, but we discard that information as soon as the application consumes it, so it
            // can't be relied upon regardless.
            builder.write_frame(frame, stats);
        }

        // MAX_DATA
        if pending.max_data && builder.frame_space_remaining() > 9 {
            pending.max_data = false;

            // `local_max_data` can grow bigger than `VarInt`.
            // For transmission inside QUIC frames we need to clamp it to the
            // maximum allowed `VarInt` size.
            let max = VarInt::try_from(self.local_max_data).unwrap_or(VarInt::MAX);

            if max > self.sent_max_data {
                // Record that a `MAX_DATA` announcing a certain window was sent. This will
                // suppress enqueuing further `MAX_DATA` frames unless either the previous
                // transmission was not acknowledged or the window further increased.
                self.sent_max_data = max;
            }

            builder.write_frame(frame::MaxData(max), stats);
        }

        // MAX_STREAM_DATA
        while builder.frame_space_remaining() > 17 {
            let id = match pending.max_stream_data.iter().next() {
                Some(x) => *x,
                None => break,
            };
            pending.max_stream_data.remove(&id);
            let Some(rs) = self
                .recv
                .get_mut(&id)
                .and_then(|s| s.as_mut())
                .and_then(|s| s.as_open_recv_mut())
            else {
                continue;
            };
            if !rs.can_send_flow_control() {
                continue;
            }

            let (max, _) = rs.max_stream_data(self.stream_receive_window);
            rs.record_sent_max_stream_data(max);
            builder.write_frame(frame::MaxStreamData { id, offset: max }, stats);
        }

        // A bounded quantum prevents a credit-heavy member from using the
        // whole packet before the ordinary STREAM scheduler can run.
        if builder.frame_space_remaining() > frame::MemberCredit::SIZE_BOUND
            && let Some(credit) = pending.member_credit.pop_first()
        {
            builder.write_frame(credit, stats);
        }

        // MAX_STREAMS
        for dir in Dir::iter() {
            if !pending.max_stream_id[dir as usize] || builder.frame_space_remaining() <= 9 {
                continue;
            }

            pending.max_stream_id[dir as usize] = false;
            self.sent_max_remote[dir as usize] = self.max_remote[dir as usize];
            let count = self.max_remote[dir as usize];
            builder.write_frame(frame::MaxStreams { dir, count }, stats);
        }

        // STREAMS_BLOCKED
        for dir in Dir::iter() {
            if self.streams_blocked[dir as usize] {
                pending.streams_blocked[dir as usize] = true;
                self.streams_blocked[dir as usize] = false;
            }

            if !pending.streams_blocked[dir as usize] || builder.frame_space_remaining() <= 9 {
                continue;
            }

            pending.streams_blocked[dir as usize] = false;
            let limit = self.max[dir as usize];
            builder.write_frame(frame::StreamsBlocked { dir, limit }, stats);
        }
    }

    pub(crate) fn set_business_paths(
        &mut self,
        preferred: Option<PathId>,
        paths: &[PathId],
        split_origin: Option<PathId>,
    ) -> Vec<PathId> {
        let has_evicted = self
            .business_occupancy
            .keys()
            .copied()
            .chain(self.pending.business_assigned.keys().copied())
            .any(|id| !paths.contains(&id) && preferred != Some(id));
        if !has_evicted
            && self.preferred_path == preferred
            && self.business_paths == paths
            && (paths.len() <= 1
                || self.business_routes.len() == self.business_occupancy.values().sum::<usize>())
        {
            return Vec::new();
        }
        let mut evicted = Vec::new();
        if has_evicted {
            for id in self
                .business_occupancy
                .keys()
                .copied()
                .chain(self.pending.business_assigned.keys().copied())
            {
                if !paths.contains(&id) && preferred != Some(id) && !evicted.contains(&id) {
                    evicted.push(id);
                }
            }
            for &id in &evicted {
                self.release_business_path(id);
            }
        }
        let previous = self.preferred_path;
        self.preferred_path = preferred;
        self.business_paths.clear();
        self.business_paths.extend_from_slice(paths);
        // Until the connection can split streams, unassigned business follows
        // the ordinary route. Once it can, pin those senders to that old route.
        if paths.len() > 1
            && let Some(path) = split_origin
                .into_iter()
                .chain(previous)
                .chain(preferred)
                .find(|id| paths.contains(id))
        {
            for route in self
                .business_routes
                .values_mut()
                .filter(|route| route.path.is_none())
            {
                route.path = Some(path);
                *self.business_occupancy.entry(path).or_default() += 1;
                for id in &route.carriers {
                    if let Some(stream) = self.send.get_mut(id).and_then(Option::as_mut) {
                        self.pending.assign(stream, Some(path));
                    }
                }
            }
        }
        evicted
    }

    /// The caller publishes this event only on qualification of a second
    /// comparable direct path, rather than on every RTT sample.
    pub(crate) fn split_existing_business(&mut self, original: PathId, spare: PathId) {
        // A split hint cannot reinstate a path excluded by this publication.
        if !self.business_paths.contains(&original)
            || !self.business_paths.contains(&spare)
            || self.business_occupancy.get(&original).copied().unwrap_or(0) < 2
            || self.business_occupancy.contains_key(&spare)
        {
            return;
        }
        let route = self
            .business_routes
            .values_mut()
            .filter(|route| route.path == Some(original))
            .max_by_key(|route| route.opened)
            .expect("occupied original path");
        route.path = Some(spare);
        *self
            .business_occupancy
            .get_mut(&original)
            .expect("occupied original path") -= 1;
        self.business_occupancy.insert(spare, 1);
        for id in &route.carriers {
            if let Some(stream) = self.send.get_mut(id).and_then(Option::as_mut) {
                self.pending.assign(stream, Some(spare));
            }
        }
    }

    pub(crate) fn assign_business_path(&mut self, id: StreamId, business: StreamId) {
        if self.business_streams.contains_key(&id) {
            return;
        }

        let path = if let Some(route) = self.business_routes.get_mut(&business) {
            route.carriers.push(id);
            route.path
        } else {
            let path = if self.business_paths.len() > 1 {
                self.business_paths.iter().copied().min_by_key(|path| {
                    let count = self.business_occupancy.get(path).copied().unwrap_or(0);
                    (count, Some(*path) != self.preferred_path)
                })
            } else {
                None
            };
            self.business_routes.insert(
                business,
                BusinessRoute {
                    opened: self.next_business_order,
                    path,
                    carriers: vec![id],
                },
            );
            self.next_business_order += 1;
            if let Some(path) = path {
                *self.business_occupancy.entry(path).or_default() += 1;
            }
            path
        };
        self.business_streams.insert(id, business);
        if let Some(stream) = self.send.get_mut(&id).and_then(Option::as_mut) {
            self.pending.assign(stream, path);
        }
    }

    pub(crate) fn release_business_stream(&mut self, id: StreamId) {
        let Some(business) = self.business_streams.remove(&id) else {
            return;
        };
        let route = self
            .business_routes
            .get_mut(&business)
            .expect("live business route");
        route.carriers.retain(|carrier| *carrier != id);
        if !route.carriers.is_empty() {
            return;
        }
        // The released send half may still be delivering bytes or FIN on this path.
        if let Some(path) = self
            .business_routes
            .remove(&business)
            .expect("live business route")
            .path
        {
            let occupancy = self
                .business_occupancy
                .get_mut(&path)
                .expect("occupied business path");
            *occupancy -= 1;
            if *occupancy == 0 {
                self.business_occupancy.remove(&path);
            }
        }
    }

    pub(crate) fn release_business_path(&mut self, path: PathId) {
        self.business_paths.retain(|id| *id != path);
        self.business_occupancy.remove(&path);
        for route in self.business_routes.values_mut() {
            if route.path == Some(path) {
                route.path = None;
            }
        }
        for stream in self.send.values_mut().flatten() {
            if stream.business_path == Some(path) {
                self.pending.assign(stream, None);
            }
        }
    }

    /// Release a closed path, including any public sticky affinity on it.
    pub(crate) fn retire_path(&mut self, path: PathId) {
        self.release_business_path(path);
        for stream in self.send.values_mut().flatten() {
            if stream.affinity == super::StreamAffinity::Sticky(path) {
                stream.affinity = super::StreamAffinity::Any;
                self.pending.reroute(stream);
            }
        }
    }

    pub(crate) fn return_business_to_preferred_path(&mut self) {
        self.business_paths.clear();
        if self.business_occupancy.is_empty() && self.pending.business_assigned.is_empty() {
            return;
        }
        self.business_occupancy.clear();
        for route in self.business_routes.values_mut() {
            route.path = None;
        }
        for stream in self
            .send
            .values_mut()
            .flatten()
            .filter(|stream| stream.business_path.is_some())
        {
            self.pending.assign(stream, None);
        }
    }

    pub(crate) fn has_business_on_path(&self, path: PathId) -> bool {
        self.business_occupancy.contains_key(&path) || self.has_business_sender_on_path(path)
    }

    pub(crate) fn has_business_sender_on_path(&self, path: PathId) -> bool {
        self.pending.business_assigned.contains_key(&path)
    }

    pub(in crate::connection) fn write_stream_frames<'a, 'b>(
        &mut self,
        builder: &mut PacketBuilder<'a, 'b>,
        stats: &mut FrameStats,
        path: PathId,
        allow_unassigned: bool,
    ) {
        // Control gets the first small frame; remaining packet space goes
        // through the existing data scheduler regardless of control load.
        let mut allow_control = true;
        while builder.frame_space_remaining() > frame::Stream::SIZE_BOUND {
            // Reserve enough for the largest header and SendBuffer's minimum.
            let control = (allow_control
                && builder.frame_space_remaining() > frame::Stream::SIZE_BOUND + 8)
                .then(|| self.pending.pop_member_control(path, allow_unassigned))
                .flatten();
            allow_control = false;
            let reserved = control.is_some();
            let Some(entry) = control.or_else(|| self.pending.pop(path, allow_unassigned)) else {
                break;
            };
            let id = entry.id;
            let stream = self
                .send
                .get_mut(&id)
                .and_then(Option::as_mut)
                .expect("queued stream has a live send half");
            stream.queued = None;
            if stream.is_reset() || !stream.is_pending() {
                continue;
            }

            // Now that we know the `StreamId`, we can better account for how many bytes
            // are required to encode it.
            let mut max_buf_size = builder.frame_space_remaining() - 1 - VarInt::size(id.into());
            if reserved {
                // Leave room for an explicit length even when the small
                // control quantum would otherwise look like the packet end.
                max_buf_size = (max_buf_size - 8).min(256);
            }
            let (offsets, encode_length) = stream.pending.poll_transmit(max_buf_size);
            let encode_length = encode_length || reserved;
            let fin = offsets.end == stream.pending.offset()
                && matches!(stream.state, SendState::DataSent { .. });
            if fin {
                stream.fin_pending = false;
            }

            if stream.is_pending() {
                // Requeue incremental streams after peers; preserve the legacy
                // interrupted-send behavior for default non-incremental streams.
                let interrupted = !stream.incremental && !reserved;
                self.pending.push(id, stream, interrupted);
            }

            let range = offsets.clone();
            #[cfg(feature = "ring")]
            let witness_offset = range.start;
            let meta = frame::StreamMeta { id, offsets, fin };
            builder.write_frame(meta.encoder(encode_length), stats);
            #[cfg(feature = "ring")]
            let witness_payload_start = builder.buf.len();
            #[cfg(feature = "miocube-test-hooks")]
            crate::packet_witness::trace_stream_path(
                "tx",
                id,
                path,
                range.start,
                range.end - range.start,
            );
            stream.pending.get_into(range, builder.buf);
            #[cfg(feature = "ring")]
            if crate::packet_witness::enabled() {
                let payload_len = builder.buf.len() - witness_payload_start;
                let payload_sha256 = super::super::packet_builder::witness_sha256(
                    &builder.buf.as_mut_slice()[witness_payload_start..],
                );
                builder.trace_payload_digest(
                    "STREAM",
                    Some(id),
                    Some(witness_offset),
                    payload_len,
                    payload_sha256,
                );
            }
        }
    }

    #[cfg(test)]
    fn write_frames_for_test(&mut self, capacity: usize) -> frame::StreamMetaVec {
        let buf = &mut Vec::with_capacity(capacity);
        let mut tbuf =
            crate::connection::TransmitBuf::new(buf, core::num::NonZeroUsize::MIN, 1_200);
        tbuf.start_new_datagram_with_size(capacity);
        let builder = &mut PacketBuilder::simple_data_buf(&mut tbuf);
        let stats = &mut FrameStats::default();
        self.write_stream_frames(builder, stats, PathId::ZERO, true);
        builder.sent_frames().stream_frames.clone()
    }

    #[cfg(test)]
    fn write_frames_for_test_with_fairness(
        &mut self,
        capacity: usize,
        fair: bool,
    ) -> frame::StreamMetaVec {
        for stream in self.send.values_mut().flatten() {
            if !stream.incremental_explicit {
                stream.incremental = fair;
            }
        }
        self.write_frames_for_test(capacity)
    }

    pub(crate) fn received_ack_of(&mut self, frame: frame::StreamMeta) {
        let mut entry = match self.send.entry(frame.id) {
            hash_map::Entry::Vacant(_) => return,
            hash_map::Entry::Occupied(e) => e,
        };

        let Some(stream) = entry.get_mut().as_mut() else {
            // Because we only call this after sending data on this stream,
            // this closure should be unreachable. If we did somehow screw that up,
            // then we might hit an underflow below with unpredictable effects down
            // the line. Best to short-circuit.
            return;
        };

        if stream.is_reset() {
            // We account for outstanding data on reset streams at time of reset
            return;
        }
        let id = frame.id;
        let acked = frame.offsets.end - frame.offsets.start;
        self.unacked_data -= acked;
        if stream.member_control {
            self.unacked_member_control -= acked;
        }
        let was_pending = stream.is_pending();
        let finished = stream.ack(frame);
        if finished || (was_pending && !stream.is_pending()) {
            self.pending.remove(stream);
        }
        if !finished {
            // The stream is unfinished or may still need retransmits
            return;
        }

        self.pending.forget(stream);
        entry.remove_entry();
        self.stream_freed(id, StreamHalf::Send);
        self.events.push_back(StreamEvent::Finished { id });
    }

    pub(crate) fn retransmit(&mut self, frame: frame::StreamMeta) {
        let Some(stream) = self.send.get_mut(&frame.id).and_then(|s| s.as_mut()) else {
            // Loss of data on a closed stream is a noop
            return;
        };
        if stream.is_reset() {
            return;
        }
        stream.fin_pending |= frame.fin;
        stream.pending.retransmit(frame.offsets);
        if stream.is_pending() {
            self.pending.push(frame.id, stream, false);
        }
    }

    pub(crate) fn retransmit_all_for_0rtt(&mut self) {
        for dir in Dir::iter() {
            for index in 0..self.next[dir as usize] {
                let id = StreamId::new(Side::Client, dir, index);
                let Some(stream) = self.send.get_mut(&id).and_then(|s| s.as_mut()) else {
                    continue;
                };
                if stream.is_reset() || (stream.pending.is_fully_acked() && !stream.fin_pending) {
                    // Stream data can't be acked in 0-RTT, so we must not have sent anything on
                    // this stream
                    continue;
                }
                stream.pending.retransmit_all_for_0rtt();
                self.pending.push(id, stream, false);
            }
        }
    }

    pub(crate) fn received_max_streams(
        &mut self,
        dir: Dir,
        count: u64,
    ) -> Result<(), TransportError> {
        if count > MAX_STREAM_COUNT {
            return Err(TransportError::FRAME_ENCODING_ERROR(
                "unrepresentable stream limit",
            ));
        }

        let current = &mut self.max[dir as usize];
        if count > *current {
            *current = count;
            self.streams_blocked[dir as usize] = false;
            self.events.push_back(StreamEvent::Available { dir });
        }

        Ok(())
    }

    /// Handle increase to connection-level flow control limit
    pub(crate) fn received_max_data(&mut self, n: VarInt) {
        self.max_data = self.max_data.max(n.into());
    }

    pub(crate) fn received_max_stream_data(
        &mut self,
        id: StreamId,
        offset: u64,
    ) -> Result<(), TransportError> {
        if id.initiator() != self.side && id.dir() == Dir::Uni {
            debug!("got MAX_STREAM_DATA on recv-only {}", id);
            return Err(TransportError::STREAM_STATE_ERROR(
                "MAX_STREAM_DATA on recv-only stream",
            ));
        }

        // Create state for this stream if the remote peer created it.
        self.ensure_remote(id);

        let (ordinary_limit, reserve) = self.write_limits();
        let max_send_data = self.max_send_data(id);
        if let Some(ss) = self
            .send
            .get_mut(&id)
            .map(get_or_insert_send(max_send_data, self.default_incremental))
        {
            if ss.increase_max_data(offset) {
                if Self::stream_write_limit(ss, ordinary_limit, reserve) > 0 {
                    self.events.push_back(StreamEvent::Writable { id });
                } else if !ss.connection_blocked {
                    // The stream is still blocked on the connection flow control
                    // window. In order to get unblocked when the window relaxes
                    // it needs to be in the connection blocked list.
                    ss.connection_blocked = true;
                    self.connection_blocked.push(id);
                }
            }
        } else if id.initiator() == self.side && self.is_local_unopened(id) {
            debug!("got MAX_STREAM_DATA on unopened {}", id);
            return Err(TransportError::STREAM_STATE_ERROR(
                "MAX_STREAM_DATA on unopened stream",
            ));
        }

        Ok(())
    }

    pub(super) fn consume_member_control(&mut self, count: u64) -> bool {
        if count == 0 {
            return false;
        }
        self.control_consumed += count;
        self.control_credit_dirty = true;
        true
    }

    /// Returns the maximum amount of data this is allowed to be written on the connection
    pub(super) fn write_limits(&self) -> (u64, u64) {
        let credit = self.max_data - self.data_sent;
        let ordinary = self.unacked_data - self.unacked_member_control;
        let reserve = if self.bi_control_reserve {
            MEMBER_CONTROL_BYTES.min(self.send_window / 4)
        } else {
            0
        };
        // The peer's connection credit and our actual retransmission window
        // are independent constraints; ordinary streams must leave both.
        (
            credit
                .saturating_sub(reserve)
                .min(self.send_window.saturating_sub(reserve + ordinary)),
            credit
                .min(reserve.saturating_sub(self.unacked_member_control))
                .min(
                    MEMBER_CONTROL_BYTES
                        .saturating_sub(self.control_sent - self.peer_control_consumed),
                ),
        )
    }

    pub(super) fn stream_write_limit(stream: &Send, ordinary: u64, control: u64) -> u64 {
        if stream.member_control {
            control.min(MEMBER_CONTROL_STREAM_BYTES.saturating_sub(stream.pending.unacked()))
        } else {
            ordinary
        }
    }

    #[cfg(test)]
    fn write_limit(&self) -> u64 {
        self.write_limits().0
    }

    /// Yield stream events
    pub(crate) fn poll(&mut self) -> Option<StreamEvent> {
        if let Some(dir) = Dir::iter().find(|&i| mem::replace(&mut self.opened[i as usize], false))
        {
            return Some(StreamEvent::Opened { dir });
        }

        let (ordinary, control) = self.write_limits();
        if ordinary > 0 || control > 0 {
            for index in (0..self.connection_blocked.len()).rev() {
                let id = self.connection_blocked[index];
                let Some(stream) = self.send.get_mut(&id).and_then(Option::as_mut) else {
                    self.connection_blocked.swap_remove(index);
                    continue;
                };
                if Self::stream_write_limit(stream, ordinary, control) == 0 {
                    continue;
                }
                self.connection_blocked.swap_remove(index);
                stream.connection_blocked = false;
                if stream.is_writable() && stream.max_data > stream.offset() {
                    return Some(StreamEvent::Writable { id });
                }
            }
        }

        self.events.pop_front()
    }

    /// Queues MAX_STREAM_ID frames in `pending` if needed
    ///
    /// Returns whether any frames were queued.
    pub(crate) fn queue_max_stream_id(&mut self, pending: &mut Retransmits) -> bool {
        let mut queued = false;
        for dir in Dir::iter() {
            let diff = self.max_remote[dir as usize] - self.sent_max_remote[dir as usize];
            // To reduce traffic, only announce updates if at least 1/8 of the flow control window
            // has been consumed.
            if diff > self.max_concurrent_remote_count[dir as usize] / 8
                || (dir == Dir::Bi && self.bi_control_reserve && diff != 0)
            {
                pending.max_stream_id[dir as usize] = true;
                queued = true;
            }
        }
        queued
    }

    /// Check for errors entailed by the peer's use of `id` as a send stream
    fn validate_receive_id(&mut self, id: StreamId) -> Result<(), TransportError> {
        if self.side == id.initiator() {
            match id.dir() {
                Dir::Uni => {
                    return Err(TransportError::STREAM_STATE_ERROR(
                        "illegal operation on send-only stream",
                    ));
                }
                Dir::Bi if id.index() >= self.next[Dir::Bi as usize] => {
                    return Err(TransportError::STREAM_STATE_ERROR(
                        "operation on unopened stream",
                    ));
                }
                Dir::Bi => {}
            };
        } else {
            let limit = self.max_remote[id.dir() as usize];
            if id.index() >= limit {
                return Err(TransportError::STREAM_LIMIT_ERROR(""));
            }
        }
        Ok(())
    }

    /// Whether a locally initiated stream has never been open
    pub(crate) fn is_local_unopened(&self, id: StreamId) -> bool {
        id.index() >= self.next[id.dir() as usize]
    }

    pub(crate) fn set_max_concurrent(&mut self, dir: Dir, count: VarInt) {
        self.flow_control_adjusted = true;
        let count = u64::from(count);
        let window = if dir == Dir::Bi && self.bi_control_reserve {
            // Compact windows share the first slot between business and
            // maintenance at count 1. Growing to 2 separates them, without
            // admitting a second business ahead of maintenance.
            match count {
                0 => 0,
                1 | 2 => count + 1,
                _ => (count + BI_CONTROL_SLOTS).min(MAX_STREAM_COUNT),
            }
        } else {
            count
        };
        self.max_concurrent_remote_count[dir as usize] = window;
        self.ensure_remote_streams(dir);
    }

    pub(crate) fn enable_bi_control_reserve(&mut self) {
        if self.bi_control_reserve {
            return;
        }
        let count = self.max_concurrent_remote_count[Dir::Bi as usize];
        self.bi_control_reserve = true;
        self.set_max_concurrent(Dir::Bi, VarInt::from_u64(count).unwrap());
    }

    pub(crate) fn max_concurrent(&self, dir: Dir) -> u64 {
        self.allocated_remote_count[dir as usize]
    }

    pub(crate) fn set_send_window(&mut self, send_window: u64) {
        self.send_window = send_window;
    }

    /// Set the receive_window and returns whether the receive_window has been
    /// expanded or shrunk: true if expanded, false if shrunk.
    pub(crate) fn set_receive_window(&mut self, receive_window: VarInt) -> bool {
        let receive_window = receive_window.into();
        let mut expanded = false;
        if receive_window > self.receive_window {
            self.local_max_data = self
                .local_max_data
                .saturating_add(receive_window - self.receive_window);
            expanded = true;
        } else {
            let diff = self.receive_window - receive_window;
            self.receive_window_shrink_debt = self.receive_window_shrink_debt.saturating_add(diff);
        }
        self.receive_window = receive_window;
        expanded
    }

    /// Insert `(id, None)` placeholders for a locally-initiated stream into `send` (and `recv`
    /// for bidi). Called from `Streams::open`; the caller guarantees the id is fresh.
    pub(super) fn insert_local(&mut self, id: StreamId) {
        debug_assert_eq!(id.initiator(), self.side);
        assert!(self.send.insert(id, None).is_none());
        if id.dir() == Dir::Bi {
            self.local_bi_halves += 2;
            let recv = self.free_recv.pop();
            assert!(self.recv.insert(id, recv).is_none());
        }
    }

    /// Allocate any new remote streams when a packet arrives for a stream id.
    /// Any streams above `next_remote` are considered in the default state, avoiding allocations.
    /// Once we receive a packet for a new remote stream, we advance `next_remote` and allocate
    /// actual state. If there's a gap, we insert `None` placeholders for the missing streams.
    /// Returns `true` if `id` was a newly allocated remote stream.
    fn ensure_remote(&mut self, id: StreamId) -> bool {
        let dir = id.dir();
        let dir_idx = dir as usize;

        // If we initiated this stream, nothing to do
        if id.initiator() == self.side
            // If this stream is larger than the max allowed, return.
            // NOTE: STREAM/RESET_STREAM already enforces this, however STOP_SENDING/MAX_STREAM_DATA do not
            || id.index() >= self.max_remote[dir_idx]
            // If this stream has already been opened, nothing to do
            || id.index() < self.next_remote[dir_idx]
        {
            return false;
        }

        // Create all of the streams between the largest opened and this stream.
        for i in self.next_remote[dir_idx]..=id.index() {
            let id = StreamId::new(!self.side, dir, i);
            let recv = self.free_recv.pop();
            assert!(self.recv.insert(id, recv).is_none());
            if dir == Dir::Bi {
                assert!(self.send.insert(id, None).is_none());
            }
        }
        self.next_remote[dir_idx] = id.index() + 1;
        self.opened[dir_idx] = true;
        true
    }

    /// Adds credits to the connection flow control window
    ///
    /// Returns whether a `MAX_DATA` frame should be enqueued as soon as possible.
    /// This will only be the case if the window update would is significant
    /// enough. As soon as a window update with a `MAX_DATA` frame has been
    /// queued, the [`Recv::record_sent_max_stream_data`] function should be called to
    /// suppress sending further updates until the window increases significantly
    /// again.
    pub(super) fn add_read_credits(&mut self, credits: u64) -> ShouldTransmit {
        if credits > self.receive_window_shrink_debt {
            let net_credits = credits - self.receive_window_shrink_debt;
            self.local_max_data = self.local_max_data.saturating_add(net_credits);
            self.receive_window_shrink_debt = 0;
        } else {
            self.receive_window_shrink_debt -= credits;
        }

        if self.local_max_data > VarInt::MAX.into_inner() {
            return ShouldTransmit(false);
        }

        // Only announce a window update if it's significant enough
        // to make it worthwhile sending a MAX_DATA frame.
        // We use a fraction of the configured connection receive window to make
        // the decision, to accommodate for connection using bigger windows requiring
        // less updates.
        let diff = self.local_max_data - self.sent_max_data.into_inner();
        ShouldTransmit(diff >= (self.receive_window / 8))
    }

    /// Update counters for removal of a stream
    pub(super) fn stream_freed(&mut self, id: StreamId, half: StreamHalf) {
        if id.initiator() != self.side {
            let fully_free = id.dir() == Dir::Uni
                || match half {
                    StreamHalf::Send => !self.recv.contains_key(&id),
                    StreamHalf::Recv => !self.send.contains_key(&id),
                };
            if fully_free {
                self.allocated_remote_count[id.dir() as usize] -= 1;
                self.ensure_remote_streams(id.dir());
            }
        } else if id.dir() == Dir::Bi {
            self.local_bi_halves -= 1;
            if !self.paired_data.is_empty()
                && !self.send.contains_key(&id)
                && !self.recv.contains_key(&id)
            {
                self.paired_data.remove(&id);
            }
        }
        if half == StreamHalf::Send {
            self.send_streams -= 1;
        }
    }

    pub(super) fn stream_recv_freed(&mut self, id: StreamId, recv: StreamRecv) {
        self.free_recv.push(recv.free(self.stream_receive_window));
        self.stream_freed(id, StreamHalf::Recv);
    }

    pub(super) fn max_send_data(&self, id: StreamId) -> VarInt {
        let remote = self.side != id.initiator();
        match id.dir() {
            Dir::Uni => self.initial_max_stream_data_uni,
            // Remote/local appear reversed here because the transport parameters are named from
            // the perspective of the peer.
            Dir::Bi if remote => self.initial_max_stream_data_bidi_local,
            Dir::Bi => self.initial_max_stream_data_bidi_remote,
        }
    }
}

#[inline]
pub(super) fn get_or_insert_send(
    max_data: VarInt,
    incremental: bool,
) -> impl Fn(&mut Option<Box<Send>>) -> &mut Box<Send> {
    move |opt| opt.get_or_insert_with(|| Send::new(max_data, incremental))
}

pub(super) fn check_member_control_send(stream: Option<&Send>) -> Result<(), ClosedStream> {
    if stream.is_some_and(|stream| !stream.member_control && stream.offset() != 0) {
        return Err(ClosedStream { _private: () });
    }
    Ok(())
}

pub(super) fn mark_member_control_recv(
    slot: &mut Option<StreamRecv>,
    receive_window: u64,
    buffered: u64,
) -> Result<(u64, u64), ClosedStream> {
    let (arrived, consumed) = match slot.as_ref().and_then(StreamRecv::as_open_recv) {
        Some(stream) if stream.member_control => return Ok((0, 0)),
        Some(stream) => (stream.end, stream.credited_bytes()),
        None => (0, 0),
    };
    if buffered + (arrived - consumed) > MEMBER_CONTROL_BYTES {
        return Err(ClosedStream { _private: () });
    }
    get_or_insert_recv(receive_window)(slot).member_control = true;
    Ok((arrived, consumed))
}

#[inline]
pub(super) fn get_or_insert_recv(
    initial_max_data: u64,
) -> impl FnMut(&mut Option<StreamRecv>) -> &mut Recv {
    move |opt| {
        *opt = opt.take().map(|s| match s {
            StreamRecv::Free(recv) => StreamRecv::Open(recv),
            s => s,
        });
        opt.get_or_insert_with(|| StreamRecv::Open(Recv::new(initial_max_data)))
            .as_open_recv_mut()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::{
        ReadableError, RecvStream, SendStream, TransportErrorCode, WriteError,
        connection::State as ConnState, connection::Streams,
    };
    use bytes::Bytes;

    fn make(side: Side) -> StreamsState {
        StreamsState::new(
            side,
            128u32.into(),
            128u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
            true,
        )
    }

    #[test]
    fn bi_control_reserve_tracks_initial_and_dynamic_windows() {
        let bi = Dir::Bi as usize;
        for (count, window) in [
            (0, 0),
            (1, 2),
            (2, 3),
            (3, 5),
            (100, 102),
            (MAX_STREAM_COUNT - 1, MAX_STREAM_COUNT),
            (MAX_STREAM_COUNT, MAX_STREAM_COUNT),
        ] {
            let limit = VarInt::from_u64(count).unwrap();
            let mut state = StreamsState::new(
                Side::Server,
                7u32.into(),
                limit,
                1024,
                1024u32.into(),
                1024u32.into(),
                true,
            );
            assert_eq!(state.max_concurrent(Dir::Bi), count);
            state.enable_bi_control_reserve();
            assert_eq!(state.max_remote[bi], window);
            state.enable_bi_control_reserve();
            state.set_max_concurrent(Dir::Bi, limit);
            assert_eq!(state.max_concurrent_remote_count[bi], window);
            assert_eq!(state.max_concurrent(Dir::Bi), window);
            assert_eq!(state.max_remote[bi], window);
            assert_eq!(state.max_concurrent(Dir::Uni), 7);
            state.set_max_concurrent(Dir::Bi, 0u32.into());
            assert_eq!(state.max_concurrent_remote_count[bi], 0);
            assert_eq!(state.max_remote[bi], window);
        }

        // Even a small window cannot replenish IDs beyond the cumulative cap.
        let mut state = make(Side::Server);
        state.max_remote[bi] = MAX_STREAM_COUNT - 1;
        state.next_remote[bi] = state.max_remote[bi] - state.allocated_remote_count[bi];
        state.next_reported_remote[bi] = state.next_remote[bi];
        state.enable_bi_control_reserve();
        assert_eq!(state.max_remote[bi], MAX_STREAM_COUNT);
        assert_eq!(state.max_concurrent(Dir::Bi), 129);
    }

    #[test]
    fn bi_control_reserve_keeps_pairing_available_at_business_capacity() {
        let conn_state = ConnState::established();
        let mut state = make(Side::Client);
        state.enable_bi_control_reserve();
        state.received_max_streams(Dir::Bi, 102).unwrap();
        let mut streams = Streams {
            state: &mut state,
            conn_state: &conn_state,
        };
        for _ in 0..100 {
            streams.open_single_business().unwrap();
        }
        assert!(!streams.idle_two_credit_window());
        assert!(!streams.single_business_unblocked());
        assert!(streams.open_single_business().is_none());
        assert!(streams.open_bi_with_reserve(2).is_none());
        assert!(streams.open_paired_data().is_none());
        assert_eq!(streams.open_bi_with_reserve(1).unwrap().index(), 100);
        assert!(streams.open_bi_with_reserve(1).is_none());
        assert_eq!(streams.open(Dir::Bi).unwrap().index(), 101);
        assert!(streams.open(Dir::Bi).is_none());
    }

    #[test]
    fn pair_can_complete_with_ninety_nine_live_single_streams() {
        let conn_state = ConnState::established();
        let mut state = make(Side::Client);
        state.enable_bi_control_reserve();
        state.received_max_streams(Dir::Bi, 102).unwrap();
        let mut streams = Streams {
            state: &mut state,
            conn_state: &conn_state,
        };
        for _ in 0..99 {
            streams.open_single_business().unwrap();
        }
        assert_eq!(streams.open_paired_data().unwrap().index(), 99);
        assert!(streams.open_single_business().is_none());
        assert_eq!(streams.open(Dir::Bi).unwrap().index(), 100);
        assert_eq!(streams.remaining_bi(), 1);
    }

    #[test]
    fn bi_control_reserve_waits_for_both_paired_halves() {
        let conn_state = ConnState::established();
        let mut state = make(Side::Client);
        state.enable_bi_control_reserve();
        state.received_max_streams(Dir::Bi, 5).unwrap();
        let mut streams = Streams {
            state: &mut state,
            conn_state: &conn_state,
        };
        streams.open_single_business().unwrap();
        let paired = streams.open_paired_data().unwrap();
        assert!(streams.open_single_business().is_none());
        streams.open(Dir::Bi).unwrap();
        streams.state.received_max_streams(Dir::Bi, 6).unwrap();
        streams.state.recv.remove(&paired);
        streams.state.stream_freed(paired, StreamHalf::Recv);
        assert!(!streams.single_business_unblocked());
        assert!(streams.open_single_business().is_none());
        streams.state.send.remove(&paired);
        streams.state.stream_freed(paired, StreamHalf::Send);
        assert!(streams.single_business_unblocked());
        streams.open_single_business().unwrap();
        assert!(streams.open_single_business().is_none());
        streams.open_bi_with_reserve(1).unwrap();
        streams.open(Dir::Bi).unwrap();
    }

    #[test]
    fn idle_credit_counts_both_halves_and_rolls_back_early_data() {
        let mut state = make(Side::Client);
        state.max[Dir::Bi as usize] = 3;
        let conn_state = ConnState::established();
        let mut streams = Streams {
            state: &mut state,
            conn_state: &conn_state,
        };
        let id = streams.open(Dir::Bi).unwrap();
        assert_eq!(streams.state.local_bi_halves, 2);
        streams.state.send.remove(&id);
        streams.state.stream_freed(id, StreamHalf::Send);
        assert!(!streams.idle_two_credit_window());
        streams.state.recv.remove(&id);
        streams.state.stream_freed(id, StreamHalf::Recv);
        assert!(streams.idle_two_credit_window());
        streams.state.enable_bi_control_reserve();
        streams.open_single_business().unwrap();
        assert!(streams.open_bi_with_reserve(1).is_none());
        streams.open(Dir::Bi).unwrap();

        let mut early = make(Side::Client);
        early.max[Dir::Bi as usize] = 2;
        early.enable_bi_control_reserve();
        let mut streams = Streams {
            state: &mut early,
            conn_state: &conn_state,
        };
        streams.open_paired_data().unwrap();
        streams.state.zero_rtt_rejected();
        assert!(streams.idle_two_credit_window());
        assert!(streams.state.paired_data.is_empty());
    }

    #[test]
    fn trivial_flow_control() {
        let mut client = StreamsState::new(
            Side::Client,
            1u32.into(),
            1u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
            true,
        );
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        const MESSAGE_SIZE: usize = 2048;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[0; MESSAGE_SIZE]),
                    },
                    2048
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 2048);
        assert_eq!(client.local_max_data - initial_max, 0);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(MESSAGE_SIZE).unwrap().unwrap().bytes.len(),
            MESSAGE_SIZE
        );
        assert!(chunks.next(0).unwrap().is_none());
        let should_transmit = chunks.finalize();
        assert!(should_transmit.0);
        assert!(pending.max_stream_id[Dir::Uni as usize]);
        assert_eq!(client.local_max_data - initial_max, MESSAGE_SIZE as u64);
    }

    #[test]
    fn reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 2048]),
                    },
                    2048
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 2048);
        assert_eq!(client.local_max_data - initial_max, 0);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        let mut chunks = recv.read(true).unwrap();
        chunks.next(1024).unwrap();
        let _ = chunks.finalize();
        assert_eq!(client.local_max_data - initial_max, 1024);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );

        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);

        // Ensure reading after a reset doesn't issue redundant credit
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(1024).unwrap_err(),
            crate::ReadError::Reset(0u32.into())
        );
        let _ = chunks.finalize();
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);
    }

    #[test]
    fn reset_after_empty_frame_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 4096,
                        fin: false,
                        data: Bytes::from_static(&[0; 0]),
                    },
                    0
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 0);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);
    }

    #[test]
    fn duplicate_reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
    }

    #[test]
    fn recv_stopped() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 32]),
                    },
                    32
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.local_max_data, initial_max);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        recv.stop(0u32.into()).unwrap();
        assert_eq!(recv.pending.stop_sending.len(), 1);
        assert!(!recv.pending.max_data);

        assert!(recv.stop(0u32.into()).is_err());
        assert_eq!(recv.read(true).err(), Some(ReadableError::ClosedStream));
        assert_eq!(recv.read(false).err(), Some(ReadableError::ClosedStream));
        assert!(recv.is_ordered().is_err());

        assert_eq!(client.local_max_data - initial_max, 32);
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 32,
                        fin: true,
                        data: Bytes::from_static(&[0; 16]),
                    },
                    16
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.local_max_data - initial_max, 48);
        assert!(!client.recv.contains_key(&id));
    }

    #[test]
    fn recv_stream_ordering_mode() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: false,
                    data: Bytes::from_static(b"hello"),
                },
                5,
            )
            .unwrap();

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        assert_eq!(recv.is_ordered(), Ok(true));
        let _ = recv.read(false).unwrap().finalize();
        assert_eq!(recv.is_ordered(), Ok(false));
    }

    #[test]
    fn stopped_reset() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        // Server opens stream
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 32])
                    },
                    32
                )
                .unwrap(),
            ShouldTransmit(false)
        );

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        recv.stop(0u32.into()).unwrap();
        assert_eq!(pending.stop_sending.len(), 1);
        assert!(!pending.max_data);

        // Server complies
        let prev_max = client.max_remote[Dir::Uni as usize];
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 32u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert!(!client.recv.contains_key(&id), "stream state is freed");
        assert_eq!(client.max_remote[Dir::Uni as usize], prev_max + 1);
    }

    /// Connection-level credit for a stream that is both stopped and reset must be issued once
    #[test]
    fn stopped_reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: false,
                    data: Bytes::from_static(&[0; 32]),
                },
                32,
            )
            .unwrap();

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        recv.stop(0u32.into()).unwrap();
        assert_eq!(client.local_max_data - initial_max, 32);

        let _ = client
            .received_reset(frame::ResetStream {
                id,
                error_code: 0u32.into(),
                final_offset: 64u32.into(),
            })
            .unwrap();
        assert_eq!(client.data_recvd, 64);
        assert_eq!(client.local_max_data - initial_max, 64);
    }

    /// Connection-level credit for a stream that is both reset and stopped must be issued once
    #[test]
    fn reset_stopped_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: false,
                    data: Bytes::from_static(&[0; 32]),
                },
                32,
            )
            .unwrap();
        let _ = client
            .received_reset(frame::ResetStream {
                id,
                error_code: 0u32.into(),
                final_offset: 64u32.into(),
            })
            .unwrap();
        assert_eq!(client.local_max_data - initial_max, 64);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        recv.stop(0u32.into()).unwrap();
        assert_eq!(client.data_recvd, 64);
        assert_eq!(client.local_max_data - initial_max, 64);
    }

    #[test]
    fn member_control_returns_discarded_credit_once() {
        for (mark_before_read, stop_before_reset) in
            [(true, false), (true, true), (false, true), (false, false)]
        {
            let mut client = make(Side::Client);
            let id = StreamId::new(Side::Server, Dir::Bi, 0);
            let mut pending = Retransmits::default();
            let initial_max = client.local_max_data;
            let _ = client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 8]),
                    },
                    8,
                )
                .unwrap();
            if mark_before_read {
                client.mark_member_control(id, &mut pending).unwrap();
            }
            {
                let mut recv = RecvStream {
                    id,
                    state: &mut client,
                    pending: &mut pending,
                };
                let mut chunks = recv.read(true).unwrap();
                assert_eq!(chunks.next(3).unwrap().unwrap().bytes.len(), 3);
                let _ = chunks.finalize();
                if stop_before_reset {
                    recv.stop(0u32.into()).unwrap();
                }
            }
            if stop_before_reset {
                if !mark_before_read {
                    client.mark_member_control(id, &mut pending).unwrap();
                }
                assert_eq!((client.control_arrived, client.control_consumed), (8, 8));
            }
            let reset = frame::ResetStream {
                id,
                error_code: 0u32.into(),
                final_offset: 20u32.into(),
            };
            let _ = client.received_reset(reset).unwrap();
            if !mark_before_read && !stop_before_reset {
                client.mark_member_control(id, &mut pending).unwrap();
            }
            client.queue_member_control_consumed(&mut pending);
            assert_eq!((client.control_arrived, client.control_consumed), (20, 20));
            assert_eq!(client.data_recvd, 20);
            assert_eq!(client.local_max_data - initial_max, 20);
            assert_eq!(pending.member_credit.len(), 1);
            let credit = *pending.member_credit.first().unwrap();
            assert_eq!(credit.offset.into_inner(), 20);

            let mut sender = make(Side::Server);
            sender.bi_control_reserve = true;
            sender.control_sent = 20;
            sender.received_member_credit(credit).unwrap();
            sender.received_member_credit(credit).unwrap();
            assert_eq!(sender.peer_control_consumed, 20);

            pending.member_credit.clear();
            let _ = client.received_reset(reset).unwrap();
            if !stop_before_reset {
                RecvStream {
                    id,
                    state: &mut client,
                    pending: &mut pending,
                }
                .stop(0u32.into())
                .unwrap();
            }
            client.queue_member_control_consumed(&mut pending);
            assert!(pending.member_credit.is_empty());
            assert_eq!((client.control_arrived, client.control_consumed), (20, 20));
            assert_eq!(client.local_max_data - initial_max, 20);
        }
    }

    #[test]
    fn failed_member_control_mark_does_not_change_either_half() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Bi, 0);
        let mut pending = Retransmits::default();
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: MEMBER_CONTROL_BYTES,
                    fin: false,
                    data: Bytes::from_static(&[0]),
                },
                1,
            )
            .unwrap();
        assert!(client.send.get(&id).unwrap().is_none());
        assert!(client.mark_member_control(id, &mut pending).is_err());
        assert!(client.send.get(&id).unwrap().is_none());
        assert!(
            !client.recv[&id]
                .as_ref()
                .unwrap()
                .as_open_recv()
                .unwrap()
                .member_control
        );
        assert_eq!((client.control_arrived, client.control_consumed), (0, 0));
        assert!(pending.member_credit.is_empty());
    }

    #[test]
    fn send_stopped() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 42u32.into(),
            initial_max_stream_data_uni: 42u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let id = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();

        let mut stream = SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };

        let error_code = 0u32.into();
        stream.state.received_stop_sending(id, error_code);
        assert!(
            stream
                .state
                .events
                .contains(&StreamEvent::Stopped { id, error_code })
        );
        stream.state.events.clear();

        assert_eq!(stream.write(&[]), Err(WriteError::Stopped(error_code)));

        stream.reset(0u32.into()).unwrap();
        assert_eq!(stream.write(&[]), Err(WriteError::ClosedStream));

        // A duplicate frame is a no-op
        stream.state.received_stop_sending(id, error_code);
        assert!(stream.state.events.is_empty());
    }

    #[test]
    fn finished_or_reset_send_is_closed_even_when_flow_control_is_blocked() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 2u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::established());

        for finish in [true, false] {
            let id = Streams {
                state: &mut server,
                conn_state: &state,
            }
            .open(Dir::Uni)
            .unwrap();
            let mut stream = SendStream {
                id,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            if finish {
                stream.finish().unwrap();
            } else {
                stream.reset(0u32.into()).unwrap();
            }
            assert_eq!(stream.write(&[]), Err(WriteError::ClosedStream));
        }
    }

    #[test]
    fn final_offset_flow_control() {
        let mut client = make(Side::Client);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id: StreamId::new(Side::Server, Dir::Uni, 0),
                    error_code: 0u32.into(),
                    final_offset: VarInt::MAX,
                })
                .unwrap_err()
                .code,
            TransportErrorCode::FLOW_CONTROL_ERROR
        );
    }

    #[test]
    fn stream_priority() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 10u32.into(),
            initial_max_stream_data_bidi_remote: 10u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id_high = streams.open(Dir::Bi).unwrap();
        let id_mid = streams.open(Dir::Bi).unwrap();
        let id_low = streams.open(Dir::Bi).unwrap();

        let mut mid = SendStream {
            id: id_mid,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        mid.write(b"mid").unwrap();

        let mut low = SendStream {
            id: id_low,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        low.set_priority(-1).unwrap();
        low.write(b"low").unwrap();

        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(1).unwrap();
        high.write(b"high").unwrap();

        let meta = server.write_frames_for_test(40);
        assert_eq!(meta[0].id, id_high);
        assert_eq!(meta[1].id, id_mid);
        assert_eq!(meta[2].id, id_low);

        assert!(!server.can_send_any_stream_data());
        assert_eq!(server.pending.len(), 0);
    }

    #[test]
    fn affinity_queues_share_priority_and_recency() {
        use crate::StreamAffinity::{Any, Sticky};
        let mut queue = PendingStreamsQueue::default();
        let ids = [0, 1, 2, 3].map(|i| StreamId::new(Side::Client, Dir::Uni, i));
        let mut sends = ids.map(|_| Send::new(1u32.into(), true));
        let path = PathId::ZERO;
        for (i, send) in sends.iter_mut().enumerate() {
            send.affinity = if i == 0 { Any } else { Sticky(path) };
            send.fin_pending = true;
            if i == 3 {
                send.priority = 1;
            }
            queue.reroute(send);
            queue.push(ids[i], send, false);
        }
        assert_eq!(queue.pop(path, true).unwrap().id, ids[3]);
        sends[3].queued = None;
        queue.forget(&mut sends[3]);
        for _ in 0..2 {
            for i in 0..3 {
                assert_eq!(queue.pop(path, true).unwrap().id, ids[i]);
                sends[i].queued = None;
                queue.push(ids[i], &mut sends[i], false);
            }
        }
        sends[0].affinity = Sticky(path);
        queue.reroute(&mut sends[0]);
        for i in 0..3 {
            assert_eq!(queue.pop(path, true).unwrap().id, ids[i]);
            sends[i].queued = None;
            queue.forget(&mut sends[i]);
        }
        assert_eq!(queue.len(), 0);
        assert!(queue.assigned.is_empty());
    }

    #[test]
    fn unblocking_requeues_after_eligible_streams() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 2u32.into(),
            initial_max_data: 1000u32.into(),
            initial_max_stream_data_bidi_remote: 1000u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };
        let first = streams.open(Dir::Bi).unwrap();
        let second = streams.open(Dir::Bi).unwrap();
        for id in [first, second] {
            SendStream {
                id,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            }
            .write(&[0; 200])
            .unwrap();
        }

        let frames = server.write_frames_for_test(40);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].id, first);

        SendStream {
            id: first,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        }
        .set_affinity(crate::StreamAffinity::Block)
        .unwrap();
        assert_eq!(server.pending.len(), 1);
        let frames = server.write_frames_for_test(40);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].id, second);
        assert_eq!(server.pending.len(), 1);

        SendStream {
            id: first,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        }
        .set_affinity(crate::StreamAffinity::Any)
        .unwrap();
        let frames = server.write_frames_for_test(1000);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].id, second);
        assert_eq!(frames[1].id, first);
        assert_eq!(server.pending.len(), 0);
    }

    #[test]
    fn sticky_override_and_block_preserve_business_route_until_path_retirement() {
        use crate::StreamAffinity::{Any, Block, Sticky};

        let mut sender = make(Side::Client);
        sender.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 128u32.into(),
            initial_max_stream_data_uni: 128u32.into(),
            ..TransportParameters::default()
        });
        let primary = PathId::ZERO;
        let alternate = PathId::from(1u8);
        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let id = Streams {
            state: &mut sender,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();
        sender.set_business_paths(Some(primary), &[primary, alternate], None);

        let mut stream = SendStream {
            id,
            state: &mut sender,
            pending: &mut pending,
            conn_state: &state,
        };
        stream.mark_business().unwrap();
        stream.write(b"route me").unwrap();
        stream.finish().unwrap();
        stream.set_affinity(Sticky(alternate)).unwrap();
        assert!(sender.has_business_sender_on_path(primary));
        assert!(!sender.can_send_stream_data(primary, false));
        assert!(sender.can_send_stream_data(alternate, false));

        SendStream {
            id,
            state: &mut sender,
            pending: &mut pending,
            conn_state: &state,
        }
        .set_affinity(Block)
        .unwrap();
        assert!(!sender.can_send_stream_data(primary, true));
        assert!(!sender.can_send_stream_data(alternate, true));
        SendStream {
            id,
            state: &mut sender,
            pending: &mut pending,
            conn_state: &state,
        }
        .set_affinity(Any)
        .unwrap();
        assert!(sender.can_send_stream_data(primary, false));

        SendStream {
            id,
            state: &mut sender,
            pending: &mut pending,
            conn_state: &state,
        }
        .set_affinity(Sticky(alternate))
        .unwrap();
        sender.retire_path(alternate);
        assert!(sender.can_send_stream_data(primary, false));
        assert!(!sender.can_send_stream_data(alternate, false));
        assert_eq!(sender.send[&id].as_ref().unwrap().affinity, Any);
        assert_eq!(sender.write_frames_for_test(128)[0].id, id);
    }

    #[test]
    fn business_allocation_counts_held_leases_across_release_and_retirement() {
        let mut sender = make(Side::Client);
        sender.set_params(&TransportParameters {
            initial_max_streams_bidi: 8u32.into(),
            initial_max_data: 128u32.into(),
            initial_max_stream_data_bidi_remote: 16u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let paths = [PathId::ZERO, PathId::from(1u8), PathId::from(2u8)];
        let open = |sender: &mut StreamsState, pending: &mut Retransmits| {
            let id = Streams {
                state: sender,
                conn_state: &state,
            }
            .open(Dir::Bi)
            .unwrap();
            let mut stream = SendStream {
                id,
                state: sender,
                pending,
                conn_state: &state,
            };
            stream.mark_business().unwrap();
            stream.write(b"held").unwrap();
            stream.finish().unwrap();
            id
        };
        sender.set_business_paths(Some(paths[0]), &paths[..1], None);
        let first = open(&mut sender, &mut pending);
        sender.set_business_paths(Some(paths[0]), &paths, None);
        let second = open(&mut sender, &mut pending);
        let third = open(&mut sender, &mut pending);
        let fourth = open(&mut sender, &mut pending);
        assert_eq!(sender.business_routes[&first].path, Some(paths[0]));
        assert_eq!(sender.business_routes[&second].path, Some(paths[1]));
        assert_eq!(sender.business_routes[&third].path, Some(paths[2]));
        assert_eq!(sender.business_routes[&fourth].path, Some(paths[0]));

        sender.release_business_stream(first);
        sender.release_business_stream(fourth);
        assert!(sender.has_business_sender_on_path(paths[0]));
        let fifth = open(&mut sender, &mut pending);
        assert_eq!(
            sender.business_routes[&fifth].path,
            Some(paths[0]),
            "released leases do not count the send halves still draining their FIN"
        );
        sender.assign_business_path(fifth, fifth); // Repeated marking does not acquire another lease.
        sender.release_business_stream(fifth);
        sender.release_business_stream(fifth);
        let sixth = open(&mut sender, &mut pending);
        assert_eq!(sender.business_routes[&sixth].path, Some(paths[0]));

        sender.release_business_path(paths[2]);
        sender.set_business_paths(Some(paths[0]), &paths[..2], None);
        assert_eq!(
            sender.business_routes[&third].path,
            Some(paths[0]),
            "a retired route's lease is assigned even if the filtered path list is unchanged"
        );
        let seventh = open(&mut sender, &mut pending);
        assert_eq!(sender.business_routes[&seventh].path, Some(paths[1]));

        // Losing split eligibility does not require the QUIC path to close.
        let evicted = sender.set_business_paths(Some(paths[0]), &paths[..1], None);
        assert_eq!(evicted, [paths[1]]);
        sender.split_existing_business(paths[0], paths[1]);
        assert!(!sender.has_business_on_path(paths[1]));
        for id in [second, seventh] {
            assert_eq!(sender.business_routes[&id].path, None);
        }
        sender.set_business_paths(Some(paths[0]), &paths[..2], None);
        sender.split_existing_business(paths[0], paths[1]);
        assert_eq!(sender.business_routes[&seventh].path, Some(paths[1]));

        for id in [second, third, sixth, seventh] {
            sender.release_business_stream(id);
        }
        assert!(
            paths.iter().all(|path| sender.has_business_on_path(*path)
                == sender.has_business_sender_on_path(*path))
        );
        open(&mut sender, &mut pending);
        sender.zero_rtt_rejected();
        assert!(
            paths.iter().all(|path| !sender.has_business_on_path(*path)),
            "rejected early streams release both their lease and draining sender"
        );
    }

    #[test]
    #[ignore = "targeted business path allocation cost measurement"]
    fn business_path_allocation_cost() {
        use std::{hint::black_box, time::Instant};

        for count in [16u32, 100, 1024, 4096] {
            for path_count in [1, 2, 3] {
                let mut samples = Vec::new();
                let mut updates = Vec::new();
                for _ in 0..7 {
                    let mut sender = make(Side::Client);
                    sender.set_params(&TransportParameters {
                        initial_max_streams_bidi: count.into(),
                        ..TransportParameters::default()
                    });
                    let (mut pending, state) = (Retransmits::default(), ConnState::established());
                    let paths = [PathId::ZERO, PathId::from(1u8), PathId::from(2u8)];
                    let paths = &paths[..path_count];
                    sender.set_business_paths(Some(paths[0]), paths, None);
                    let mut ids = Vec::new();
                    for _ in 0..count {
                        let id = Streams {
                            state: &mut sender,
                            conn_state: &state,
                        }
                        .open(Dir::Bi)
                        .unwrap();
                        SendStream {
                            id,
                            state: &mut sender,
                            pending: &mut pending,
                            conn_state: &state,
                        }
                        .set_priority(0)
                        .unwrap();
                        ids.push(id);
                    }
                    let start = Instant::now();
                    for &id in &ids {
                        SendStream {
                            id,
                            state: &mut sender,
                            pending: &mut pending,
                            conn_state: &state,
                        }
                        .mark_business()
                        .unwrap();
                    }
                    samples.push(start.elapsed().as_nanos());
                    let start = Instant::now();
                    for _ in 0..100 {
                        sender.set_business_paths(Some(paths[0]), black_box(paths), None);
                    }
                    updates.push(start.elapsed().as_nanos() / 100);
                    assert_eq!(sender.business_streams.len(), count as usize);
                    if path_count > 1 {
                        let occupancy: Vec<_> = paths
                            .iter()
                            .map(|path| {
                                sender
                                    .business_routes
                                    .values()
                                    .filter(|route| route.path == Some(*path))
                                    .count()
                            })
                            .collect();
                        assert!(
                            occupancy.iter().max().unwrap() - occupancy.iter().min().unwrap() <= 1
                        );
                    }
                    black_box(sender);
                }
                samples.sort_unstable();
                updates.sort_unstable();
                eprintln!(
                    "BUSINESS_ALLOCATION_COST streams={count} paths={path_count} median_total_ns={} median_ns_per_stream={} same_paths_update_ns={}",
                    samples[3],
                    samples[3] / u128::from(count),
                    updates[3]
                );
            }
        }
    }

    #[test]
    fn pending_business_frames_follow_binding_changes_until_fin_is_acked() {
        for fair in [true, false] {
            let mut sender = make(Side::Client);
            sender.set_params(&TransportParameters {
                initial_max_streams_uni: 3u32.into(),
                initial_max_data: 512u32.into(),
                initial_max_stream_data_uni: 256u32.into(),
                ..TransportParameters::default()
            });
            let primary = PathId::ZERO;
            let backup = PathId::from(1u8);
            let (mut pending, state) = (Retransmits::default(), ConnState::established());
            let mut streams = Streams {
                state: &mut sender,
                conn_state: &state,
            };
            let bound = streams.open(Dir::Uni).unwrap();
            let ordinary = streams.open(Dir::Uni).unwrap();
            let draining = streams.open(Dir::Uni).unwrap();
            sender.set_business_paths(Some(primary), &[primary], None);
            let mut first = SendStream {
                id: bound,
                state: &mut sender,
                pending: &mut pending,
                conn_state: &state,
            };
            first.mark_business().unwrap();
            first.write(&[1; 100]).unwrap();
            first.finish().unwrap();

            // The first sender is already queued when a second route becomes eligible.
            sender.set_business_paths(Some(primary), &[primary, backup], None);
            assert!(sender.can_send_stream_data(primary, false));
            assert!(!sender.can_send_stream_data(backup, true));
            let partial = sender.write_frames_for_test_with_fairness(40, fair);
            assert_eq!(partial[0].id, bound);
            assert!(!partial[0].fin);

            let mut other = SendStream {
                id: ordinary,
                state: &mut sender,
                pending: &mut pending,
                conn_state: &state,
            };
            other.set_priority(2).unwrap();
            other.write(b"ordinary").unwrap();
            other.finish().unwrap();
            let mut second = SendStream {
                id: draining,
                state: &mut sender,
                pending: &mut pending,
                conn_state: &state,
            };
            second.set_priority(1).unwrap();
            second.write(b"backup").unwrap();
            second.mark_business().unwrap(); // The data was queued before assignment.
            second.finish().unwrap();
            second.release_business();
            assert!(sender.can_send_stream_data(backup, false));
            assert!(sender.has_business_sender_on_path(backup));

            // A draining sender returns to the ordinary route when its assigned path retires.
            sender.release_business_path(backup);
            assert!(!sender.can_send_stream_data(backup, false));
            assert!(!sender.has_business_sender_on_path(backup));
            let frames = sender.write_frames_for_test_with_fairness(200, fair);
            let expected = if fair {
                [ordinary, draining, bound]
            } else {
                [bound, ordinary, draining]
            };
            assert_eq!(frames.iter().map(|f| f.id).collect::<Vec<_>>(), expected);
            assert!(frames.iter().all(|f| f.fin));
            sender.release_business_stream(bound);
            assert!(!sender.can_send_stream_data(primary, true));
            assert!(sender.has_business_sender_on_path(primary));
            for frame in partial.into_iter().chain(frames) {
                sender.received_ack_of(frame);
            }
            assert!(!sender.has_business_sender_on_path(primary));
        }
    }

    #[test]
    fn requeue_stream_priority() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 1000u32.into(),
            initial_max_stream_data_bidi_remote: 1000u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id_high = streams.open(Dir::Bi).unwrap();
        let id_mid = streams.open(Dir::Bi).unwrap();

        let mut mid = SendStream {
            id: id_mid,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        assert_eq!(mid.write(b"mid").unwrap(), 3);
        assert_eq!(server.pending.len(), 1);

        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(1).unwrap();
        assert_eq!(high.write(&[0; 200]).unwrap(), 200);
        assert_eq!(server.pending.len(), 2);

        // Requeue the high priority stream to lowest priority. The initial send
        // still uses high priority since it's queued that way. After that it will
        // switch to low priority
        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(-1).unwrap();

        let meta = server.write_frames_for_test(40);
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].id, id_high);

        // After requeuing we should end up with 2 priorities - not 3
        assert_eq!(server.pending.len(), 2);

        // Send the remaining data. The initial mid priority one should go first now
        let meta = server.write_frames_for_test(1000 - 40);
        assert_eq!(meta.len(), 2);
        assert_eq!(meta[0].id, id_mid);
        assert_eq!(meta[1].id, id_high);

        assert!(!server.can_send_stream_data(PathId::ZERO, true));
        assert_eq!(server.pending.len(), 0);
    }

    #[test]
    fn same_stream_priority() {
        for fair in [true, false] {
            for incremental in [None, Some(true), Some(false)] {
                let mut server = make(Side::Server);
                server.set_params(&TransportParameters {
                    initial_max_streams_bidi: 3u32.into(),
                    initial_max_data: 300u32.into(),
                    initial_max_stream_data_bidi_remote: 300u32.into(),
                    ..TransportParameters::default()
                });
                server.default_incremental = fair;
                let expected_incremental = incremental.unwrap_or(fair);

                let (mut pending, state) = (Retransmits::default(), ConnState::established());
                let mut streams = Streams {
                    state: &mut server,
                    conn_state: &state,
                };

                // a, b and c all have the same priority
                let id_a = streams.open(Dir::Bi).unwrap();
                let id_b = streams.open(Dir::Bi).unwrap();
                let id_c = streams.open(Dir::Bi).unwrap();

                let mut stream_a = SendStream {
                    id: id_a,
                    state: &mut server,
                    pending: &mut pending,
                    conn_state: &state,
                };

                // Verify the stream's default incremental value before and after setting it
                assert_eq!(stream_a.incremental().unwrap(), fair);

                if let Some(i) = incremental {
                    stream_a.set_incremental(i).unwrap();
                }

                assert_eq!(stream_a.incremental().unwrap(), expected_incremental);
                stream_a.write(&[b'a'; 100]).unwrap();

                let mut stream_b = SendStream {
                    id: id_b,
                    state: &mut server,
                    pending: &mut pending,
                    conn_state: &state,
                };

                // Allocate the stream using the default
                stream_b.set_priority(0).unwrap();
                if let Some(i) = incremental {
                    stream_b.set_incremental(i).unwrap();
                }

                assert_eq!(stream_b.incremental().unwrap(), expected_incremental);
                stream_b.write(&[b'b'; 100]).unwrap();

                let mut stream_c = SendStream {
                    id: id_c,
                    state: &mut server,
                    pending: &mut pending,
                    conn_state: &state,
                };

                if let Some(i) = incremental {
                    stream_c.set_incremental(i).unwrap();
                }

                stream_c.write(&[b'c'; 100]).unwrap();

                let mut metas = vec![];

                // loop until all the streams are written
                loop {
                    let meta = server.write_frames_for_test(40);
                    if meta.is_empty() {
                        break;
                    }
                    metas.extend(meta);
                }

                assert!(!server.can_send_any_stream_data());
                assert_eq!(server.pending.len(), 0);

                let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();

                if expected_incremental {
                    // When fairness is enabled, if we run out of buffer space to write out a
                    // stream, the stream is re-queued after all the streams
                    // with the same priority.
                    assert_eq!(
                        stream_ids,
                        vec![id_a, id_b, id_c, id_a, id_b, id_c, id_a, id_b, id_c]
                    );
                } else {
                    // When fairness is disabled the stream is re-queued before all the other
                    // streams with the same priority.
                    assert_eq!(
                        stream_ids,
                        vec![id_a, id_a, id_a, id_b, id_b, id_b, id_c, id_c, id_c]
                    );
                }
            }
        }
    }

    #[test]
    fn fair_scheduling_with_strict_priority() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 7u32.into(),
            initial_max_data: 700u32.into(),
            initial_max_stream_data_bidi_remote: 700u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        // a, b, c, and d have the default urgency
        // e, f have the highest urgency; g the lowest
        // c, d, and e are non-incremental
        let id_a = streams.open(Dir::Bi).unwrap();
        let id_b = streams.open(Dir::Bi).unwrap();
        let id_c = streams.open(Dir::Bi).unwrap();
        let id_d = streams.open(Dir::Bi).unwrap();
        let id_e = streams.open(Dir::Bi).unwrap();
        let id_f = streams.open(Dir::Bi).unwrap();
        let id_g = streams.open(Dir::Bi).unwrap();

        let mut stream_a = SendStream {
            id: id_a,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_a.set_priority(0).unwrap();
        stream_a.set_incremental(true).unwrap();
        stream_a.write(&[b'a'; 100]).unwrap();

        let mut stream_b = SendStream {
            id: id_b,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_b.set_priority(0).unwrap();
        stream_b.set_incremental(true).unwrap();
        stream_b.write(&[b'b'; 100]).unwrap();

        let mut stream_d = SendStream {
            id: id_d,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_d.set_priority(0).unwrap();
        stream_d.set_incremental(false).unwrap();
        stream_d.write(&[b'd'; 100]).unwrap();

        // Write to C *after* D to test stream ID order rather than write order.
        let mut stream_c = SendStream {
            id: id_c,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_c.set_priority(0).unwrap();
        stream_c.set_incremental(false).unwrap();
        stream_c.write(&[b'c'; 100]).unwrap();

        let mut stream_e = SendStream {
            id: id_e,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        // Mark stream e as non-incremental with the highest priority
        stream_e.set_priority(i32::MAX).unwrap();
        stream_e.set_incremental(false).unwrap();
        stream_e.write(&[b'e'; 100]).unwrap();

        let mut stream_f = SendStream {
            id: id_f,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_f.set_priority(i32::MAX).unwrap();
        stream_f.set_incremental(true).unwrap();
        stream_f.write(&[b'f'; 100]).unwrap();

        let mut stream_g = SendStream {
            id: id_g,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_g.set_priority(i32::MIN).unwrap();
        stream_g.set_incremental(true).unwrap();
        stream_g.write(&[b'g'; 100]).unwrap();

        let mut metas = vec![];

        // loop until all the streams are written
        loop {
            let meta = server.write_frames_for_test(40);
            if meta.is_empty() {
                break;
            }
            metas.extend(meta);
        }

        assert!(!server.can_send_any_stream_data());
        assert_eq!(server.pending.len(), 0);

        let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            stream_ids,
            vec![
                id_e, id_e, id_e, // non-incremental before incremental, highest urgency
                id_f, id_f, id_f, // high-prio i=true sends before low-prio i=false
                id_c, id_c, id_c, id_d, id_d, id_d, // non-incremental tie sorts by stream ID
                id_a, id_b, id_a, id_b, id_a, id_b, // incremental, round-robin scheduling
                id_g, id_g, id_g // incremental, scheduled alone due to lowest priority
            ]
        );
    }

    #[test]
    fn priority_bump() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 300u32.into(),
            initial_max_stream_data_bidi_remote: 300u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        // a, and b have the same priority, c has higher priority
        let id_a = streams.open(Dir::Bi).unwrap();
        let id_b = streams.open(Dir::Bi).unwrap();
        let id_c = streams.open(Dir::Bi).unwrap();

        let mut stream_a = SendStream {
            id: id_a,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_a.set_incremental(false).unwrap();
        stream_a.write(&[b'a'; 100]).unwrap();

        let mut stream_b = SendStream {
            id: id_b,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_b.set_incremental(false).unwrap();
        stream_b.write(&[b'b'; 100]).unwrap();

        let mut metas = vec![];

        // Write the first chunk of stream_a
        let meta = server.write_frames_for_test(40);
        assert!(!meta.is_empty());
        metas.extend(meta);

        // Queue stream_c which has higher priority
        let mut stream_c = SendStream {
            id: id_c,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_c.set_priority(1).unwrap();
        stream_c.set_incremental(false).unwrap();
        stream_c.write(&[b'b'; 100]).unwrap();

        // loop until all the streams are written
        loop {
            let meta = server.write_frames_for_test(40);
            if meta.is_empty() {
                break;
            }
            metas.extend(meta);
        }

        assert!(!server.can_send_stream_data(PathId::ZERO, true));
        assert_eq!(server.pending.len(), 0);

        let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            stream_ids,
            // stream_c bumps stream_a which had already been partly written out
            // when stream_c completes, resume stream_a since its stream_id is lower
            vec![id_a, id_c, id_c, id_c, id_a, id_a, id_b, id_b, id_b]
        );
    }

    #[test]
    fn unfair_priority_bump() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 300u32.into(),
            initial_max_stream_data_bidi_remote: 300u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        // a, and b have the same priority, c has higher priority
        let id_a = streams.open(Dir::Bi).unwrap();
        let id_b = streams.open(Dir::Bi).unwrap();
        let id_c = streams.open(Dir::Bi).unwrap();

        let mut stream_a = SendStream {
            id: id_a,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_a.write(&[b'a'; 100]).unwrap();

        let mut stream_b = SendStream {
            id: id_b,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_b.write(&[b'b'; 100]).unwrap();

        let mut metas = vec![];

        // Write the first chunk of stream_a
        let meta = server.write_frames_for_test_with_fairness(40, false);
        assert!(!meta.is_empty());
        metas.extend(meta);

        // Queue stream_c which has higher priority
        let mut stream_c = SendStream {
            id: id_c,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_c.set_priority(1).unwrap();
        stream_c.write(&[b'b'; 100]).unwrap();

        // loop until all the streams are written
        loop {
            let meta = server.write_frames_for_test_with_fairness(40, false);
            if meta.is_empty() {
                break;
            }
            metas.extend(meta);
        }

        assert!(!server.can_send_stream_data(PathId::ZERO, true));
        assert_eq!(server.pending.len(), 0);

        let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            stream_ids,
            // stream_c bumps stream_b but doesn't bump stream_a which had already been partly
            // written out
            vec![id_a, id_a, id_a, id_c, id_c, id_c, id_b, id_b, id_b]
        );
    }

    #[test]
    fn stop_finished() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        // Server finishes stream
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[0; 32]),
                },
                32,
            )
            .unwrap();
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();
        assert!(client.recv.get_mut(&id).is_none(), "stream is freed");
    }

    // Verify that a stream that's been reset doesn't cause the appearance of pending data
    #[test]
    fn reset_stream_cannot_send() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 42u32.into(),
            initial_max_stream_data_uni: 42u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id = streams.open(Dir::Uni).unwrap();
        let mut stream = SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream.write(b"hello").unwrap();
        stream.reset(0u32.into()).unwrap();

        assert_eq!(pending.reset_stream, &[(id, 0u32.into())]);
        assert!(!server.can_send_any_stream_data());
    }

    #[test]
    fn reset_streams_hold_at_most_one_send_window() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 2u32.into(),
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::established());
        let window: alloc::sync::Arc<[u8]> = vec![0xFF; server.send_window as usize].into();

        for _ in 0..2 {
            let id = Streams {
                state: &mut server,
                conn_state: &state,
            }
            .open(Dir::Uni)
            .unwrap();
            let mut stream = SendStream {
                id,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            let _ = stream.write_chunks(&mut &mut [Bytes::from_owner(window.clone())][..]);
            stream.reset(0u32.into()).unwrap();
        }

        let windows_held = alloc::sync::Arc::strong_count(&window) - 1;
        assert!(windows_held <= 1, "{windows_held} send windows held");
    }

    #[test]
    fn stream_limit_fixed() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
        // Try to open stream 128, exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Free stream 127
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 127),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn stream_limit_grows() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
        // Try to open stream 128, exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Relax limit by one
        client.set_max_concurrent(Dir::Uni, 129u32.into());

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn stream_limit_shrinks() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );

        // Tighten limit by one
        client.set_max_concurrent(Dir::Uni, 127u32.into());

        // Free stream 127
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 127),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Try to open stream 128, still exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Free stream 126
        assert_eq!(
            client.received_reset(frame::ResetStream {
                id: StreamId::new(Side::Server, Dir::Uni, 126),
                error_code: 0u32.into(),
                final_offset: 0u32.into(),
            }),
            Ok(ShouldTransmit(false))
        );
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 126),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn remote_stream_capacity() {
        let mut client = make(Side::Client);
        for _ in 0..2 {
            client.set_max_concurrent(Dir::Uni, 200u32.into());
            client.set_max_concurrent(Dir::Bi, 201u32.into());
            assert_eq!(client.max_remote[Dir::Uni as usize], 200);
            assert_eq!(client.max_remote[Dir::Bi as usize], 201);
            assert_eq!(client.allocated_remote_count[Dir::Uni as usize], 200);
            assert_eq!(client.allocated_remote_count[Dir::Bi as usize], 201);
            // Slots are materialized lazily: no remote stream has been touched yet.
            assert!(client.recv.is_empty());
            assert!(client.send.is_empty());
        }
    }

    #[test]
    fn lazy_remote_allocation_starts_empty() {
        // `StreamsState::new` must not pre-populate `send`/`recv` with placeholder slots.
        let client = StreamsState::new(
            Side::Client,
            10_000u32.into(),
            10_000u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
            true,
        );
        // No slots allocated until a stream is actually received.
        assert!(client.recv.is_empty());
        assert!(client.send.is_empty());
        assert_eq!(client.recv.capacity(), 0);
        assert_eq!(client.send.capacity(), 0);
    }

    #[test]
    fn out_of_order_implicit_open() {
        // Receiving idx=5 implicitly opens idx 0..=4. A later frame for idx=3 must be
        // processed normally, not dropped as "closed".
        const STREAM_5_PAYLOAD: &[u8] = &[0xAA; 8];
        const STREAM_3_PAYLOAD: &[u8] = &[0xBB; 4];

        let mut client = make(Side::Client);
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 5),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(STREAM_5_PAYLOAD),
                },
                STREAM_5_PAYLOAD.len(),
            ),
            Ok(ShouldTransmit(false))
        );
        assert_eq!(client.next_remote[Dir::Uni as usize], 6);
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 3),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(STREAM_3_PAYLOAD),
                },
                STREAM_3_PAYLOAD.len(),
            ),
            Ok(ShouldTransmit(false))
        );

        let id = StreamId::new(Side::Server, Dir::Uni, 3);
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(STREAM_3_PAYLOAD.len()).unwrap().unwrap().bytes,
            STREAM_3_PAYLOAD
        );
        let _ = chunks.finalize();
    }

    #[test]
    fn frame_for_closed_stream_is_dropped() {
        // After a remote stream is fully freed, a subsequent frame for the same id must be
        // dropped — absence from the map unambiguously means "closed" for ids below the
        // frontier.
        const PAYLOAD: &[u8] = &[0; 4];

        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        assert_eq!(
            client.received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(PAYLOAD),
                },
                PAYLOAD.len(),
            ),
            Ok(ShouldTransmit(false))
        );
        // Stop the stream so it's fully freed.
        let mut pending = Retransmits::default();
        RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        }
        .stop(0u32.into())
        .unwrap();
        assert!(!client.recv.contains_key(&id));

        // A stray retransmit for the freed stream must be dropped without resurrecting state.
        assert_eq!(
            client.received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(PAYLOAD),
                },
                PAYLOAD.len(),
            ),
            Ok(ShouldTransmit(false))
        );
        assert!(!client.recv.contains_key(&id));
    }

    #[test]
    fn churn_keeps_maps_bounded() {
        // Rapidly open + fully close a long sequence of remote streams. The maps must stay
        // bounded (only active streams are materialized) even though thousands of ids have
        // been used over the connection's lifetime.
        const N: u64 = 5_000;

        let mut client = make(Side::Client);
        for i in 0..N {
            let id = StreamId::new(Side::Server, Dir::Uni, i);
            assert_eq!(
                client.received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[0; 1]),
                    },
                    1,
                ),
                Ok(ShouldTransmit(false))
            );
            let mut pending = Retransmits::default();
            let mut recv = RecvStream {
                id,
                state: &mut client,
                pending: &mut pending,
            };
            let mut chunks = recv.read(true).unwrap();
            let _ = chunks.next(1).unwrap();
            assert!(chunks.next(1).unwrap().is_none());
            let _ = chunks.finalize();
        }
        // Every stream was fully drained; the map must be empty.
        assert_eq!(client.recv.len(), 0);
        assert_eq!(client.send.len(), 0);
    }

    #[test]
    fn expand_receive_window() {
        let mut server = make(Side::Server);
        let new_receive_window = 2 * server.receive_window as u32;
        let expanded = server.set_receive_window(new_receive_window.into());
        assert!(expanded);
        assert_eq!(server.receive_window, new_receive_window as u64);
        assert_eq!(server.local_max_data, new_receive_window as u64);
        assert_eq!(server.receive_window_shrink_debt, 0);
        let prev_local_max_data = server.local_max_data;

        // credit, expecting all of them added to local_max_data
        let credits = 1024u64;
        let should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, prev_local_max_data + credits);
        assert!(should_transmit.should_transmit());
    }

    #[test]
    fn shrink_receive_window() {
        let mut server = make(Side::Server);
        let new_receive_window = server.receive_window as u32 / 2;
        let prev_local_max_data = server.local_max_data;

        // shrink the receive_winbow, local_max_data is not expected to be changed
        let shrink_diff = server.receive_window - new_receive_window as u64;
        let expanded = server.set_receive_window(new_receive_window.into());
        assert!(!expanded);
        assert_eq!(server.receive_window, new_receive_window as u64);
        assert_eq!(server.local_max_data, prev_local_max_data);
        assert_eq!(server.receive_window_shrink_debt, shrink_diff);
        let prev_local_max_data = server.local_max_data;

        // credit twice, local_max_data does not change as it is absorbed by
        // receive_window_shrink_debt
        let credits = 1024u64;
        for _ in 0..2 {
            let expected_receive_window_shrink_debt = server.receive_window_shrink_debt - credits;
            let should_transmit = server.add_read_credits(credits);
            assert_eq!(
                server.receive_window_shrink_debt,
                expected_receive_window_shrink_debt
            );
            assert_eq!(server.local_max_data, prev_local_max_data);
            assert!(!should_transmit.should_transmit());
        }

        // credit again which exceeds all remaining expected_receive_window_shrink_debt
        let credits = 1024 * 512;
        let prev_local_max_data = server.local_max_data;
        let expected_local_max_data =
            server.local_max_data + (credits - server.receive_window_shrink_debt);
        let _should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, expected_local_max_data);
        assert!(server.local_max_data > prev_local_max_data);

        // credit again, all should be added to local_max_data
        let credits = 1024 * 512;
        let expected_local_max_data = server.local_max_data + credits;
        let should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, expected_local_max_data);
        assert!(should_transmit.should_transmit());
    }

    #[test]
    fn expand_send_window() {
        let mut server = make(Side::Server);

        let initial_send_window = server.send_window;
        let larger_send_window = initial_send_window * 2;

        // Set `initial_max_data` larger than `send_window` so we're limited by local flow control
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });

        assert_eq!(server.write_limit(), initial_send_window);
        assert_eq!(server.poll(), None);

        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::established();

        let stream_id = Streams {
            state: &mut server,
            conn_state: &conn_state,
        }
        .open(Dir::Uni)
        .expect("should be able to open a stream");

        let mut stream = SendStream {
            id: stream_id,
            state: &mut server,
            pending: &mut retransmits,
            conn_state: &conn_state,
        };

        // Check that the stream accepts `initial_send_window` bytes
        let initial_send_len = initial_send_window as usize;
        let data = vec![0xFFu8; initial_send_len];

        assert_eq!(stream.write(&data), Ok(initial_send_len));

        // Try to write the same data again, observe that it's blocked
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Check that we get a `Writable` event after increasing the send window
        stream.state.set_send_window(larger_send_window);
        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );

        // Check that the stream accepts the exact same amount of data again
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        assert_eq!(stream.state.poll(), None);

        // Ack the data
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: 0..larger_send_window,
            fin: false,
        });

        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );

        // Check that our full send window is available again
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));
    }

    #[test]
    fn shrink_send_window() {
        let mut server = make(Side::Server);

        let initial_send_window = server.send_window;
        let smaller_send_window = server.send_window / 2;

        // Set `initial_max_data` larger than `send_window` so we're limited by local flow control
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });

        assert_eq!(server.write_limit(), initial_send_window);
        assert_eq!(server.poll(), None);

        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::established();

        let stream_id = Streams {
            state: &mut server,
            conn_state: &conn_state,
        }
        .open(Dir::Uni)
        .expect("should be able to open a stream");

        let mut stream = SendStream {
            id: stream_id,
            state: &mut server,
            pending: &mut retransmits,
            conn_state: &conn_state,
        };

        let initial_send_len = initial_send_window as usize;

        let data = vec![0xFFu8; initial_send_len];

        // Assert that the full send window is accepted
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        assert_eq!(stream.state.write_limit(), 0);
        assert_eq!(stream.state.poll(), None);

        // Shrink our send window, assert that it's still not writable
        stream.state.set_send_window(smaller_send_window);
        assert_eq!(stream.state.write_limit(), 0);
        assert_eq!(stream.state.poll(), None);

        // Assert that data is still not accepted
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Ack some data, assert that writes are still not accepted due to outstanding sends
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: 0..smaller_send_window,
            fin: false,
        });

        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Ack the rest of the data
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: smaller_send_window..initial_send_window,
            fin: false,
        });

        // This should generate a `Writable` event
        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );
        assert_eq!(stream.state.write_limit(), smaller_send_window);

        // Assert that only `smaller_send_window` bytes are accepted
        assert_eq!(stream.write(&data), Ok(smaller_send_window as usize));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));
    }
}

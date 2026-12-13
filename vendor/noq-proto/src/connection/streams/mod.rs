use alloc::collections::BTreeSet;
use core::cmp::Reverse;
use std::io;

use bytes::Bytes;
use thiserror::Error;
use tracing::trace;

use super::spaces::Retransmits;
use crate::{
    Dir, FxHashMap, PathId, StreamId, VarInt,
    connection::streams::state::{
        BI_CONTROL_SLOTS, StreamRecv, check_member_control_send, get_or_insert_recv,
        get_or_insert_send, mark_member_control_recv,
    },
    frame, hash_map,
};

mod recv;
use recv::Recv;
pub use recv::{Chunks, ReadError, ReadableError};

mod send;
pub(crate) use send::{ByteSlice, BytesArray, Written};
use send::{BytesSource, Send, SendState};
pub use send::{FinishError, WriteError};

mod credit;

mod state;
#[allow(unreachable_pub)] // fuzzing only
pub use state::StreamsState;

/// Access to streams
pub struct Streams<'a> {
    pub(super) state: &'a mut StreamsState,
    pub(super) conn_state: &'a super::State,
}

#[allow(clippy::needless_lifetimes)] // Needed for cfg(fuzzing)
impl<'a> Streams<'a> {
    #[cfg(fuzzing)]
    pub fn new(state: &'a mut StreamsState, conn_state: &'a super::State) -> Self {
        Self { state, conn_state }
    }

    /// Open a single stream if possible
    ///
    /// Returns `None` if the streams in the given direction are currently exhausted.
    pub fn open(&mut self, dir: Dir) -> Option<StreamId> {
        self.open_with_reserve(dir, 0)
    }

    /// Two slots select business admission. Maintenance leaves only the
    /// final credit for pairing or original-path repair.
    #[doc(hidden)]
    pub fn open_bi_with_reserve(&mut self, reserve: u8) -> Option<StreamId> {
        self.open_with_reserve(Dir::Bi, self.bi_reserve(u64::from(reserve)))
    }

    fn remaining_bi(&self) -> u64 {
        let bi = Dir::Bi as usize;
        self.state.max[bi].saturating_sub(self.state.next[bi])
    }

    /// MAX_STREAMS is cumulative. Only an idle sender can share the maintenance
    /// slot with its first business; peer credit alone does not close a local half.
    #[doc(hidden)]
    pub fn idle_two_credit_window(&self) -> bool {
        self.remaining_bi() == BI_CONTROL_SLOTS && self.state.local_bi_halves == 0
    }

    fn bi_reserve(&self, reserve: u64) -> u64 {
        if !self.state.bi_control_reserve {
            return 0;
        }
        if reserve != BI_CONTROL_SLOTS {
            return reserve;
        }
        if self.idle_two_credit_window() {
            return 1;
        }
        // While a paired carrier is live, its companion can still consume
        // a credit in addition to the two shared control slots.
        BI_CONTROL_SLOTS + u64::from(!self.state.paired_data.is_empty())
    }

    /// Keep the companion reservation across half-closes and delayed resets.
    #[doc(hidden)]
    pub fn open_paired_data(&mut self) -> Option<StreamId> {
        let id = self.open_single_business()?;
        self.state.paired_data.insert(id);
        Some(id)
    }

    /// Check the business threshold and allocate under the same mutable borrow.
    #[doc(hidden)]
    pub fn open_single_business(&mut self) -> Option<StreamId> {
        self.open_with_reserve(Dir::Bi, self.bi_reserve(BI_CONTROL_SLOTS))
    }

    /// Either the last paired half or the last local half can relax admission
    /// after the peer has already returned credit.
    #[doc(hidden)]
    pub fn single_business_unblocked(&self) -> bool {
        self.remaining_bi() > self.bi_reserve(BI_CONTROL_SLOTS)
    }

    fn open_with_reserve(&mut self, dir: Dir, reserve: u64) -> Option<StreamId> {
        if self.conn_state.is_closed() {
            return None;
        }

        if self.state.next[dir as usize] >= self.state.max[dir as usize] {
            self.state.streams_blocked[dir as usize] = true;
            return None;
        }
        if self.state.max[dir as usize] - self.state.next[dir as usize] <= reserve {
            return None;
        }

        self.state.next[dir as usize] += 1;
        let id = StreamId::new(self.state.side, dir, self.state.next[dir as usize] - 1);
        self.state.insert_local(id);
        self.state.send_streams += 1;
        Some(id)
    }

    /// Accept a remotely initiated stream of a certain directionality, if possible
    ///
    /// Returns `None` if there are no new incoming streams for this connection.
    /// Has no impact on the data flow-control or stream concurrency limits.
    pub fn accept(&mut self, dir: Dir) -> Option<StreamId> {
        if self.state.next_remote[dir as usize] == self.state.next_reported_remote[dir as usize] {
            return None;
        }

        let x = self.state.next_reported_remote[dir as usize];
        self.state.next_reported_remote[dir as usize] = x + 1;
        if dir == Dir::Bi {
            self.state.send_streams += 1;
        }

        Some(StreamId::new(!self.state.side, dir, x))
    }

    #[cfg(fuzzing)]
    pub fn state(&mut self) -> &mut StreamsState {
        self.state
    }

    /// The number of streams that may have unacknowledged data.
    pub fn send_streams(&self) -> usize {
        self.state.send_streams
    }

    /// The number of remotely initiated open streams of a certain directionality.
    ///
    /// Includes remotely initiated streams, which have not been accepted via
    /// [`accept`](Self::accept). These streams count against the respective concurrency limit
    /// reported by
    /// [`Connection::max_concurrent_streams`](super::Connection::max_concurrent_streams).
    pub fn remote_open_streams(&self, dir: Dir) -> u64 {
        // total opened - total closed = total opened - (total permitted - total permitted unclosed)
        self.state.next_remote[dir as usize]
            - (self.state.max_remote[dir as usize]
                - self.state.allocated_remote_count[dir as usize])
    }
}

/// Access to streams
pub struct RecvStream<'a> {
    pub(super) id: StreamId,
    pub(super) state: &'a mut StreamsState,
    pub(super) pending: &'a mut Retransmits,
}

impl RecvStream<'_> {
    /// Charge incoming control bytes against their dedicated connection pool.
    #[doc(hidden)]
    pub fn mark_member_control(&mut self) -> Result<(), ClosedStream> {
        let stream = self
            .state
            .recv
            .get_mut(&self.id)
            .ok_or(ClosedStream { _private: () })?;
        let (arrived, consumed) = mark_member_control_recv(
            stream,
            self.state.stream_receive_window,
            self.state.control_arrived - self.state.control_consumed,
        )?;
        self.state.control_arrived += arrived;
        self.state.consume_member_control(consumed);
        self.state.queue_member_control_consumed(self.pending);
        Ok(())
    }

    /// Whether this stream is still in ordered read mode.
    ///
    /// A stream switches permanently to unordered mode when [`Self::read`] is called with
    /// `ordered` set to `false`.
    pub fn is_ordered(&self) -> Result<bool, ClosedStream> {
        let Some(stream) = self.state.recv.get(&self.id) else {
            return Err(ClosedStream { _private: () });
        };
        let Some(stream) = stream.as_ref().and_then(StreamRecv::as_open_recv) else {
            return Ok(true);
        };
        if stream.stopped {
            return Err(ClosedStream { _private: () });
        }
        Ok(stream.assembler.is_ordered())
    }

    /// Read from the given recv stream
    ///
    /// `max_length` limits the maximum size of the returned `Bytes` value; passing `usize::MAX`
    /// will yield the best performance. `ordered` will make sure the returned chunk's offset will
    /// have an offset exactly equal to the previously returned offset plus the previously returned
    /// bytes' length.
    ///
    /// Yields `Ok(None)` if the stream was finished. Otherwise, yields a segment of data and its
    /// offset in the stream. If `ordered` is `false`, segments may be received in any order, and
    /// the `Chunk`'s `offset` field can be used to determine ordering in the caller.
    ///
    /// While most applications will prefer to consume stream data in order, unordered reads can
    /// improve performance when packet loss occurs and data cannot be retransmitted before the flow
    /// control window is filled. On any given stream, you can switch from ordered to unordered
    /// reads, but ordered reads on streams that have seen previous unordered reads will return
    /// `ReadError::IllegalOrderedRead`.
    pub fn read(&mut self, ordered: bool) -> Result<Chunks<'_>, ReadableError> {
        Chunks::new(self.id, ordered, self.state, self.pending)
    }

    /// Stop accepting data on the given receive stream
    ///
    /// Discards unread data and notifies the peer to stop transmitting. Once stopped, further
    /// attempts to operate on a stream will yield `ClosedStream` errors.
    pub fn stop(&mut self, error_code: VarInt) -> Result<(), ClosedStream> {
        let mut entry = match self.state.recv.entry(self.id) {
            hash_map::Entry::Occupied(s) => s,
            hash_map::Entry::Vacant(_) => return Err(ClosedStream { _private: () }),
        };
        let stream = get_or_insert_recv(self.state.stream_receive_window)(entry.get_mut());

        let member_control = stream.member_control;
        let (read_credits, stop_sending) = stream.stop()?;
        if stop_sending.should_transmit() {
            self.pending.stop_sending.push(frame::StopSending {
                id: self.id,
                error_code,
            });
        }

        // We need to keep stopped streams around until they're finished or reset so we can update
        // connection-level flow control to account for discarded data. Otherwise, we can discard
        // state immediately.
        if !stream.final_offset_unknown() {
            let recv = entry.remove().expect("must have recv when stopping");
            self.state.stream_recv_freed(self.id, recv);
        }

        if member_control {
            self.state.consume_member_control(read_credits);
            self.state.queue_member_control_consumed(self.pending);
        }

        if self.state.add_read_credits(read_credits).should_transmit() {
            self.pending.max_data = true;
        }

        Ok(())
    }

    /// Returns the number of bytes read from this stream.
    ///
    /// This is the offset of the next byte to be read, i.e. the length of the contiguous
    /// prefix of the stream consumed by the application.
    pub fn bytes_read(&self) -> Result<u64, ClosedStream> {
        let recv = self
            .state
            .recv
            .get(&self.id)
            .and_then(|s| s.as_ref())
            .and_then(|s| s.as_open_recv())
            .ok_or(ClosedStream { _private: () })?;
        Ok(recv.assembler.bytes_read())
    }

    pub(super) fn drained_ordered_offset(&self) -> Option<u64> {
        let recv = self.state.recv.get(&self.id)?.as_ref()?.as_open_recv()?;
        let offset = recv.assembler.bytes_read();
        (!recv.stopped && recv.assembler.is_ordered() && recv.end == offset).then_some(offset)
    }

    /// Check whether this stream has been reset by the peer, returning the reset error code if so
    ///
    /// After returning `Ok(Some(_))` once, stream state will be discarded and all future calls will
    /// return `Err(ClosedStream)`.
    pub fn received_reset(&mut self) -> Result<Option<VarInt>, ClosedStream> {
        let hash_map::Entry::Occupied(entry) = self.state.recv.entry(self.id) else {
            return Err(ClosedStream { _private: () });
        };
        let Some(s) = entry.get().as_ref().and_then(|s| s.as_open_recv()) else {
            return Ok(None);
        };
        if s.stopped {
            return Err(ClosedStream { _private: () });
        }
        let Some(code) = s.reset_code() else {
            return Ok(None);
        };

        // Clean up state after application observes the reset, since there's no reason for the
        // application to attempt to read or stop the stream once it knows it's reset
        let (_, recv) = entry.remove_entry();
        self.state
            .stream_recv_freed(self.id, recv.expect("must have recv on reset"));
        self.state.queue_max_stream_id(self.pending);

        Ok(Some(code))
    }
}

/// Access to streams
pub struct SendStream<'a> {
    pub(super) id: StreamId,
    pub(super) state: &'a mut StreamsState,
    pub(super) pending: &'a mut Retransmits,
    pub(super) conn_state: &'a super::State,
}

/// Scalar-only state at the real stream write boundary.
#[cfg(feature = "miocube-test-hooks")]
#[doc(hidden)]
#[derive(Debug)]
pub struct SendStreamFlowState {
    pub connection_max_data: u64,
    pub connection_data_sent: u64,
    pub send_window: u64,
    pub unacked_data: u64,
    pub stream_max_data: u64,
    pub stream_offset: u64,
}

#[allow(clippy::needless_lifetimes)] // Needed for cfg(fuzzing)
impl<'a> SendStream<'a> {
    #[cfg(fuzzing)]
    pub fn new(
        id: StreamId,
        state: &'a mut StreamsState,
        pending: &'a mut Retransmits,
        conn_state: &'a super::State,
    ) -> Self {
        Self {
            id,
            state,
            pending,
            conn_state,
        }
    }

    /// Actual write limits for an explicitly opted-in integration diagnostic.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_flow_state(&self) -> Option<SendStreamFlowState> {
        let stream = self.state.send.get(&self.id)?.as_ref()?;
        Some(SendStreamFlowState {
            connection_max_data: self.state.max_data,
            connection_data_sent: self.state.data_sent,
            send_window: self.state.send_window,
            unacked_data: self.state.unacked_data,
            stream_max_data: stream.max_data,
            stream_offset: stream.pending.offset(),
        })
    }

    /// Send data on the given stream
    ///
    /// Returns the number of bytes successfully written.
    pub fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        Ok(self.write_source(&mut ByteSlice::from_slice(data))?.bytes)
    }

    /// Send data on the given stream
    ///
    /// Returns the number of bytes written and advances the provided `Bytes`
    /// slice, removing all completely written chunks.
    ///
    /// Note that this method might also write a partial chunk. In this case
    /// the chunk will be advanced and contain only non-written data after the call.
    pub fn write_chunks(&mut self, data: &mut &mut [Bytes]) -> Result<usize, WriteError> {
        let written = self.write_source(&mut BytesArray::from_chunks(data))?;
        *data = &mut core::mem::take(data)[written.chunks..];
        Ok(written.bytes)
    }

    fn write_source<'b, B: BytesSource<'b>>(
        &mut self,
        source: &'b mut B,
    ) -> Result<Written, WriteError> {
        if self.conn_state.is_closed() {
            trace!(%self.id, "write blocked; connection draining");
            return Err(WriteError::Blocked);
        }

        let (ordinary, control) = self.state.write_limits();

        let max_send_data = self.state.max_send_data(self.id);
        let default_incremental = self.state.default_incremental;

        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data, default_incremental))
            .ok_or(WriteError::ClosedStream)?;

        if !stream.is_writable() {
            return Err(WriteError::ClosedStream);
        }
        if let Some(code) = stream.stop_reason {
            return Err(WriteError::Stopped(code));
        }
        let limit = StreamsState::stream_write_limit(stream, ordinary, control);
        if limit == 0 {
            trace!(
                stream = %self.id, max_data = self.state.max_data, data_sent = self.state.data_sent,
                "write blocked by connection-level flow control or send window"
            );
            if !stream.connection_blocked {
                stream.connection_blocked = true;
                self.state.connection_blocked.push(self.id);
            }
            return Err(WriteError::Blocked);
        }

        let written = stream.write(source, limit)?;
        self.state.data_sent += written.bytes as u64;
        self.state.unacked_data += written.bytes as u64;
        if stream.member_control {
            self.state.unacked_member_control += written.bytes as u64;
            self.state.control_sent += written.bytes as u64;
        }
        trace!(stream = %self.id, "wrote {} bytes", written.bytes);
        self.state.pending.push(self.id, stream, false);
        Ok(written)
    }

    /// Accepted end, contiguous transport ACK end and peer MAX_STREAM_DATA.
    /// Credit is not an acknowledgment of application consumption.
    /// Returns None for retired, reset or peer-stopped send halves.
    pub fn delivery_progress(&self) -> Option<(u64, u64, u64)> {
        match self.state.send.get(&self.id)? {
            Some(s) if s.is_reset() || s.stop_reason.is_some() => None,
            Some(s) => Some((s.offset(), s.pending.fully_acked_offset(), s.max_data)),
            None => Some((0, 0, self.state.max_send_data(self.id).into())),
        }
    }

    /// Check if this stream was stopped, get the reason if it was
    pub fn stopped(&self) -> Result<Option<VarInt>, ClosedStream> {
        match self.state.send.get(&self.id).as_ref() {
            Some(Some(s)) => Ok(s.stop_reason),
            Some(None) => Ok(None),
            None => Err(ClosedStream { _private: () }),
        }
    }

    /// Finish a send stream, signalling that no more data will be sent.
    ///
    /// If this fails, no [`StreamEvent::Finished`] will be generated.
    ///
    /// [`StreamEvent::Finished`]: crate::StreamEvent::Finished
    pub fn finish(&mut self) -> Result<(), FinishError> {
        let max_send_data = self.state.max_send_data(self.id);
        let default_incremental = self.state.default_incremental;
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data, default_incremental))
            .ok_or(FinishError::ClosedStream)?;

        stream.finish()?;
        self.state.pending.push(self.id, stream, false);

        Ok(())
    }

    /// Abandon transmitting data on a stream
    ///
    /// # Panics
    /// - when applied to a receive stream
    pub fn reset(&mut self, error_code: VarInt) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let default_incremental = self.state.default_incremental;
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data, default_incremental))
            .ok_or(ClosedStream { _private: () })?;

        if matches!(stream.state, SendState::ResetSent) {
            // Redundant reset call
            return Err(ClosedStream { _private: () });
        }

        // Restore the portion of the send window consumed by the data that we aren't about to
        // send. We leave flow control alone because the peer's responsible for issuing additional
        // credit based on the final offset communicated in the RESET_STREAM frame we send.
        let unacked = stream.pending.unacked();
        self.state.unacked_data -= unacked;
        if stream.member_control {
            self.state.unacked_member_control -= unacked;
        }
        self.state.pending.forget(stream);
        stream.reset();
        self.pending.reset_stream.push((self.id, error_code));

        // Don't reopen an already-closed stream we haven't forgotten yet
        Ok(())
    }

    /// Set the priority of a stream
    ///
    /// # Panics
    /// - when applied to a receive stream
    pub fn set_priority(&mut self, priority: i32) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let default_incremental = self.state.default_incremental;
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data, default_incremental))
            .ok_or(ClosedStream { _private: () })?;

        stream.priority = priority;
        Ok(())
    }

    /// Constrain a member channel control half to dedicated QUIC write credit.
    #[doc(hidden)]
    pub fn mark_member_control(&mut self) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .ok_or(ClosedStream { _private: () })?;
        check_member_control_send(stream.as_deref())?;
        get_or_insert_send(max_send_data, self.state.default_incremental)(stream).member_control =
            true;
        Ok(())
    }

    /// Include this ordinary business stream in per-path allocation.
    pub fn mark_business(&mut self) -> Result<(), ClosedStream> {
        self.mark_business_carrier(self.id)
    }

    /// Include another send carrier of the same ordinary business.
    #[doc(hidden)]
    pub fn mark_business_carrier(&mut self, business: StreamId) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        self.state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(
                max_send_data,
                self.state.default_incremental,
            ))
            .ok_or(ClosedStream { _private: () })?;
        self.state.assign_business_path(self.id, business);
        Ok(())
    }

    /// End the ordinary business stream's ownership of its allocated path.
    pub fn release_business(&mut self) {
        self.state.release_business_stream(self.id);
    }

    /// Sets the path affinity of a stream.
    ///
    /// Applies to pending and future STREAM data, including retransmissions and FINs.
    /// Does not affect stream control frames.
    /// Unblocking requeues the stream in its priority group.
    ///
    /// # Errors
    ///
    /// Returns [`ClosedStream`] if the stream no longer exists.
    ///
    /// # Panics
    ///
    /// Panics when applied to a receive-only stream.
    pub fn set_affinity(&mut self, new_affinity: StreamAffinity) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let default_incremental = self.state.default_incremental;

        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data, default_incremental))
            .ok_or(ClosedStream { _private: () })?;

        if stream.affinity == new_affinity {
            return Ok(());
        }
        let was_blocked = stream.affinity == StreamAffinity::Block;
        if new_affinity == StreamAffinity::Block {
            self.state.pending.remove(stream);
        }
        stream.affinity = new_affinity;
        self.state.pending.reroute(stream);
        if was_blocked && !stream.is_reset() && stream.is_pending() {
            self.state.pending.push(self.id, stream, false);
        }
        Ok(())
    }

    /// Sets the send stream's incremental flag (see [RFC 9218 §4.2]).
    ///
    /// Incremental streams with the same priority are fairly multiplexed in a round-robin manner,
    /// while non-incremental streams are scheduled without interleaving. Non-incremental streams
    /// are sent before incremental ones when the priority is tied. Among non-incremental streams,
    /// lower stream IDs are favored. The default incremental value (`true`) can be changed with
    /// [`TransportConfig::send_fairness`]. Changing the incrementality of a stream with pending
    /// data may only take effect after that data has been transmitted.
    ///
    /// # Panics
    ///
    /// This call will panic when applied to a receive stream.
    ///
    /// [RFC 9218 §4.2]: https://www.rfc-editor.org/rfc/rfc9218.html#section-4.2
    /// [`TransportConfig::send_fairness`]: crate::TransportConfig::send_fairness
    pub fn set_incremental(&mut self, incremental: bool) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data, incremental))
            .ok_or(ClosedStream { _private: () })?;

        stream.incremental = incremental;
        stream.incremental_explicit = true;
        Ok(())
    }

    /// Get the priority of a stream
    ///
    /// # Panics
    /// - when applied to a receive stream
    pub fn priority(&self) -> Result<i32, ClosedStream> {
        let stream = self
            .state
            .send
            .get(&self.id)
            .ok_or(ClosedStream { _private: () })?;

        Ok(stream.as_ref().map(|s| s.priority).unwrap_or_default())
    }

    /// Returns whether the send stream is incremental.
    ///
    /// See [`set_incremental`] for how this flag affects stream scheduling.
    ///
    /// # Panics
    ///
    /// This call will panic when applied to a receive stream.
    ///
    /// [`set_incremental`]: Self::set_incremental
    pub fn incremental(&self) -> Result<bool, ClosedStream> {
        let stream = self
            .state
            .send
            .get(&self.id)
            .ok_or(ClosedStream { _private: () })?;

        Ok(stream
            .as_ref()
            .map(|s| s.incremental)
            .unwrap_or(self.state.default_incremental))
    }
}

/// Restricts which paths may carry a stream's STREAM frames.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum StreamAffinity {
    /// Uses the connection's available/backup scheduling policy.
    #[default]
    Any,
    /// Uses only this path, overriding available/backup preference but not transport limits.
    Sticky(PathId),
    /// Prevents transmission of STREAM frames for this stream.
    Block,
}

/// Pending STREAM work is indexed by the path that may carry it.
#[derive(Default)]
struct PendingStreamsQueue {
    unassigned: BTreeSet<PendingStream>,
    member_control: BTreeSet<PendingStream>,
    assigned: Vec<PathSenders>,
    business_assigned: FxHashMap<PathId, usize>,
    sequence: u64,
}

struct PathSenders {
    path: PathId,
    // A send half keeps its path between writes and after the business lease ends.
    senders: usize,
    pending: BTreeSet<PendingStream>,
    member_control: BTreeSet<PendingStream>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PendingStream {
    order: PendingOrder,
    id: StreamId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PendingOrder {
    // Explicit RFC 9218 non-incremental streams sort first at equal priority,
    // then by the lowest stream ID. Ordinary incremental work is round-robin.
    Ready(i32, bool, Reverse<u64>),
    // Preserve the established send_fairness(false) behavior for existing callers.
    Interrupted(u64),
}

impl PendingStreamsQueue {
    fn lane(&self, path: PathId) -> Option<&PathSenders> {
        self.assigned.iter().find(|lane| lane.path == path)
    }

    fn entries(&mut self, path: Option<PathId>, control: bool) -> &mut BTreeSet<PendingStream> {
        match path {
            None if control => &mut self.member_control,
            None => &mut self.unassigned,
            Some(path) => {
                let lane = self
                    .assigned
                    .iter_mut()
                    .find(|lane| lane.path == path)
                    .expect("assigned send half owns a path queue");
                if control {
                    &mut lane.member_control
                } else {
                    &mut lane.pending
                }
            }
        }
    }

    // Business selection and the public affinity are independent: a sticky
    // override must not destroy the business route that Any can later restore.
    fn assign(&mut self, stream: &mut Send, path: Option<PathId>) {
        if stream.business_path != path {
            if let Some(old) = stream.business_path {
                let count = self
                    .business_assigned
                    .get_mut(&old)
                    .expect("owned business path");
                *count -= 1;
                if *count == 0 {
                    self.business_assigned.remove(&old);
                }
            }
            if let Some(path) = path {
                *self.business_assigned.entry(path).or_default() += 1;
            }
            stream.business_path = path;
        }
        self.reroute(stream);
    }

    fn forget(&mut self, stream: &mut Send) {
        self.remove(stream);
        stream.affinity = StreamAffinity::Any;
        self.assign(stream, None);
    }

    fn reroute(&mut self, stream: &mut Send) {
        if stream.is_reset() {
            return;
        }
        let path = match stream.affinity {
            StreamAffinity::Sticky(path) => Some(path),
            StreamAffinity::Any | StreamAffinity::Block => stream.business_path,
        };
        if stream.path == path {
            return;
        }
        if let Some(entry) = stream.queued {
            self.entries(stream.path, stream.member_control)
                .remove(&entry);
        }
        if let Some(old) = stream.path {
            let index = self
                .assigned
                .iter()
                .position(|lane| lane.path == old)
                .unwrap();
            self.assigned[index].senders -= 1;
            if self.assigned[index].senders == 0 {
                self.assigned.swap_remove(index);
            }
        }
        stream.path = path;
        if let Some(path) = path {
            if let Some(lane) = self.assigned.iter_mut().find(|lane| lane.path == path) {
                lane.senders += 1;
            } else {
                self.assigned.push(PathSenders {
                    path,
                    senders: 1,
                    pending: BTreeSet::new(),
                    member_control: BTreeSet::new(),
                });
            }
        }
        if let Some(entry) = stream.queued {
            self.entries(path, stream.member_control).insert(entry);
        }
    }

    fn push(&mut self, id: StreamId, stream: &mut Send, resumed: bool) {
        if stream.queued.is_some()
            || !stream.is_pending()
            || stream.affinity == StreamAffinity::Block
        {
            return;
        }
        self.sequence += 1;
        let strict_non_incremental = !stream.incremental && stream.incremental_explicit;
        let entry = PendingStream {
            order: if resumed && !stream.incremental_explicit {
                PendingOrder::Interrupted(self.sequence)
            } else {
                let rank = if strict_non_incremental {
                    u64::from(id)
                } else {
                    self.sequence
                };
                PendingOrder::Ready(stream.priority, strict_non_incremental, Reverse(rank))
            },
            id,
        };
        self.entries(stream.path, stream.member_control)
            .insert(entry);
        stream.queued = Some(entry);
    }

    fn remove(&mut self, stream: &mut Send) {
        if let Some(entry) = stream.queued.take() {
            self.entries(stream.path, stream.member_control)
                .remove(&entry);
        }
    }

    fn pop_member_control(
        &mut self,
        path: PathId,
        allow_unassigned: bool,
    ) -> Option<PendingStream> {
        let lane = self.assigned.iter_mut().find(|lane| lane.path == path);
        let Some(lane) = lane else {
            return allow_unassigned
                .then(|| self.member_control.pop_last())
                .flatten();
        };
        if allow_unassigned && self.member_control.last() > lane.member_control.last() {
            self.member_control.pop_last()
        } else {
            lane.member_control.pop_last()
        }
    }

    fn can_send(&self, path: PathId, allow_unassigned: bool) -> bool {
        (allow_unassigned && !(self.unassigned.is_empty() && self.member_control.is_empty()))
            || self
                .lane(path)
                .is_some_and(|lane| !lane.pending.is_empty() || !lane.member_control.is_empty())
    }

    fn pop(&mut self, path: PathId, allow_unassigned: bool) -> Option<PendingStream> {
        let lane = self.assigned.iter_mut().find(|lane| lane.path == path);
        let Some(lane) = lane else {
            return allow_unassigned
                .then(|| self.unassigned.pop_last())
                .flatten();
        };
        if allow_unassigned && self.unassigned.last() > lane.pending.last() {
            self.unassigned.pop_last()
        } else {
            lane.pending.pop_last()
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.unassigned.len()
            + self.member_control.len()
            + self
                .assigned
                .iter()
                .map(|lane| lane.pending.len() + lane.member_control.len())
                .sum::<usize>()
    }
}

/// Application events about streams
#[derive(Debug, PartialEq, Eq)]
pub enum StreamEvent {
    /// One or more new streams has been opened and might be readable
    Opened {
        /// Directionality for which streams have been opened
        dir: Dir,
    },
    /// A currently open stream likely has data or errors waiting to be read
    Readable {
        /// Which stream is now readable
        id: StreamId,
    },
    /// A formerly write-blocked stream might be ready for a write or have been stopped
    ///
    /// Only generated for streams that are currently open.
    Writable {
        /// Which stream is now writable
        id: StreamId,
    },
    /// A finished stream has been fully acknowledged or stopped
    Finished {
        /// Which stream has been finished
        id: StreamId,
    },
    /// The peer asked us to stop sending on an outgoing stream
    Stopped {
        /// Which stream has been stopped
        id: StreamId,
        /// Error code supplied by the peer
        error_code: VarInt,
    },
    /// At least one new stream of a certain directionality may be opened
    Available {
        /// Directionality for which streams are newly available
        dir: Dir,
    },
}

/// Indicates whether a frame needs to be transmitted
///
/// This type wraps around bool and uses the `#[must_use]` attribute in order
/// to prevent accidental loss of the frame transmission requirement.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[must_use = "A frame might need to be enqueued"]
pub struct ShouldTransmit(bool);

impl ShouldTransmit {
    /// Returns whether a frame should be transmitted
    pub fn should_transmit(self) -> bool {
        self.0
    }
}

/// Error indicating that a stream has not been opened or has already been finished or reset
#[derive(Debug, Default, Error, Clone, PartialEq, Eq)]
#[error("closed stream")]
pub struct ClosedStream {
    _private: (),
}

impl From<ClosedStream> for io::Error {
    fn from(x: ClosedStream) -> Self {
        Self::new(io::ErrorKind::NotConnected, x)
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum StreamHalf {
    Send,
    Recv,
}

/// A helper trait to unify Bytes, `Vec<u8>` and `&[u8]` as sources of bytes
pub(super) trait BytesOrSlice<'a>: AsRef<[u8]> + 'a {
    fn len(&self) -> usize {
        self.as_ref().len()
    }
    fn is_empty(&self) -> bool {
        self.as_ref().is_empty()
    }
    fn into_bytes(self) -> Bytes;
}

impl BytesOrSlice<'_> for Bytes {
    fn into_bytes(self) -> Bytes {
        self
    }
}

impl<'a> BytesOrSlice<'a> for &'a [u8] {
    fn into_bytes(self) -> Bytes {
        Bytes::copy_from_slice(self)
    }
}

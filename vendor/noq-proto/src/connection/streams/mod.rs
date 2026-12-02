use std::{
    cmp::Reverse,
    collections::{BTreeSet, hash_map},
    io,
};

use bytes::Bytes;
use thiserror::Error;
use tracing::trace;

use super::spaces::Retransmits;
use crate::{
    Dir, PathId, StreamId, VarInt,
    connection::streams::state::{StreamRecv, get_or_insert_recv, get_or_insert_send},
    frame,
};

mod recv;
use recv::Recv;
pub use recv::{Chunks, ReadError, ReadableError};

mod send;
pub(crate) use send::{ByteSlice, BytesArray, Written};
use send::{BytesSource, Send, SendState};
pub use send::{FinishError, WriteError};

mod credit;
pub use credit::{MemberReceiveCredit, MemberTerminalCredit};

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

    /// Open an application stream while preserving explicitly enabled control credit.
    #[doc(hidden)]
    pub fn open_bi_with_control_reserve(&mut self) -> Option<StreamId> {
        self.open_with_reserve(Dir::Bi, u64::from(self.state.bi_control_reserve))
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
        let stream = self.state.recv.get_mut(&self.id)
            .map(get_or_insert_recv(self.state.stream_receive_window))
            .ok_or(ClosedStream { _private: () })?;
        if !stream.member_control {
            let consumed = stream.assembler.bytes_read();
            let buffered = self.state.control_arrived - self.state.control_consumed;
            if buffered + stream.end - consumed > state::MEMBER_CONTROL_BYTES {
                return Err(ClosedStream { _private: () });
            }
            stream.member_control = true;
            self.state.control_arrived += stream.end;
            self.state.consume_member_control(consumed);
            self.state.queue_member_control_consumed(self.pending);
        }
        Ok(())
    }

    /// Read the effective admitted member receive quota.
    #[doc(hidden)]
    pub fn member_receive_credit(&self) -> Option<MemberReceiveCredit> {
        let credit = self.state.credit.get(&self.id)?;
        if credit.terminal {
            return None;
        }
        let recv = self.state.recv.get(&self.id)?;
        let arrived = recv.as_ref().and_then(StreamRecv::as_open_recv).map_or(0, |stream| stream.end);
        Some(credit.receive_status(arrived))
    }

    /// Increase the effective admitted member receive offset.
    #[doc(hidden)]
    pub fn grant_member_receive(&mut self, offset: u64) {
        if let Some(credit) = self.state.credit.get_mut(&self.id) {
            credit.grant(self.pending, self.id, offset);
        }
    }

    /// Ask the peer to fence and return any unspent quota from this epoch.
    #[doc(hidden)]
    pub fn recall_member_receive(&mut self) {
        if let Some(credit) = self.state.credit.get_mut(&self.id) {
            credit.recall(self.pending, self.id);
        }
    }

    /// Connection-wide receive state, independent of this stream's lifetime.
    #[doc(hidden)]
    pub fn member_terminal_credit(&self) -> MemberTerminalCredit {
        self.state.terminal_credit.receive
    }

    /// Whether this stream draws payload from the connection's terminal class.
    #[doc(hidden)]
    pub fn is_member_terminal(&self) -> bool {
        self.state.credit.get(&self.id).is_some_and(|credit| credit.terminal)
    }

    /// Set a connection-wide terminal payload ceiling already reserved by the node.
    #[doc(hidden)]
    pub fn grant_member_terminal_receive(&mut self, offset: u64) {
        self.state.terminal_credit.grant(self.pending, offset);
    }

    /// Fence unused class credit before transferring its reservation.
    #[doc(hidden)]
    pub fn recall_member_terminal_receive(&mut self) {
        self.state.terminal_credit.recall(self.pending);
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
        let reset = stream.reset_code().is_some();
        let terminal_discard = self.state.credit.get(&self.id)
            .filter(|credit| credit.terminal && !reset && !stream.final_offset_unknown())
            .map_or(0, |credit| stream.end.saturating_sub(stream.assembler.bytes_read().max(credit.receive_prefix)));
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

        if member_control && !reset {
            self.state.consume_member_control(read_credits);
            self.state.queue_member_control_consumed(self.pending);
        }
        self.state.account_terminal_receive(0, terminal_discard);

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
#[cfg(feature = "miopunch-test-hooks")]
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

    /// Whether a blocked write generated a member flow-credit update.
    #[doc(hidden)]
    pub fn member_send_credit_pending(&self) -> bool {
        self.state.credit.get(&self.id).is_some_and(|credit| {
            self.pending.member_credit.iter().any(|entry| {
                entry.id == self.id || (credit.terminal
                    && entry.operation.into_inner() == crate::frame::MemberCredit::TERMINAL_NEED)
            })
        })
    }

    /// Opt in one admitted MioCube stream to explicit transport credit.
    #[doc(hidden)]
    pub fn configure_member_credit(&mut self, send_prefix: u64, receive_prefix: u64, terminal: bool) -> Result<(), crate::TransportError> {
        assert!(self.state.bi_control_reserve, "member connection required");
        if self.state.recv.get(&self.id).and_then(Option::as_ref)
            .and_then(StreamRecv::as_open_recv).is_some_and(|stream| stream.end > receive_prefix)
        {
            return Err(crate::TransportError::FLOW_CONTROL_ERROR("business payload arrived before carrier admission"));
        }
        let previous = self.state.credit.insert(self.id, credit::Credit::new(send_prefix, receive_prefix, terminal));
        assert!(previous.is_none(), "configure member carrier only once");
        Ok(())
    }

    /// Actual write limits for an explicitly opted-in integration diagnostic.
    #[cfg(feature = "miopunch-test-hooks")]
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
        *data = &mut std::mem::take(data)[written.chunks..];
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

        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data))
            .ok_or(WriteError::ClosedStream)?;

        if let Some(code) = stream.stop_reason {
            return Err(WriteError::Stopped(code));
        }
        let mut limit = StreamsState::stream_write_limit(stream, ordinary, control);
        let mut terminal_prefix = None;
        if let Some(credit) = self.state.credit.get_mut(&self.id) {
            let wanted = source.wanted();
            let lease = if credit.terminal {
                let offset = stream.offset();
                let prefix = credit.send_prefix.saturating_sub(offset);
                terminal_prefix = Some(prefix);
                let cap = credit.terminal_send_limit(offset);
                if limit > prefix && cap > prefix && stream.max_data > offset + prefix {
                    let wanted = wanted.saturating_sub(prefix).min(cap - prefix);
                    cap.min(prefix + self.state.terminal_credit.write_limit(self.pending, self.id, wanted))
                } else {
                    cap.min(prefix)
                }
            } else {
                credit.send_limit(self.pending, self.id, stream.offset(), wanted)
            };
            if limit != 0 && lease == 0 && wanted != 0 && (!credit.terminal || stream.max_data > stream.offset()) {
                // A GRANT wakes this writer; ordinary MAX_DATA or ACKs do not.
                return Err(WriteError::Blocked);
            }
            limit = limit.min(lease);
        }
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
        if let Some(prefix) = terminal_prefix {
            self.state.terminal_credit.submitted(self.id, (written.bytes as u64).saturating_sub(prefix));
        }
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
        self.state.terminal_credit.cancel_write(self.id, self.pending);
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data))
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
        self.state.terminal_credit.cancel_write(self.id, self.pending);
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data))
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
        self.state.pending.remove(stream);
        self.state.pending.assign(stream, None);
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
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .map(get_or_insert_send(max_send_data))
            .ok_or(ClosedStream { _private: () })?;

        stream.priority = priority;
        Ok(())
    }

    /// Constrain a member channel control half to dedicated QUIC write credit.
    #[doc(hidden)]
    pub fn mark_member_control(&mut self) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self.state.send.get_mut(&self.id)
            .map(get_or_insert_send(max_send_data))
            .ok_or(ClosedStream { _private: () })?;
        assert_eq!(stream.offset(), 0, "mark control before writing");
        stream.member_control = true;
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
            .map(get_or_insert_send(max_send_data))
            .ok_or(ClosedStream { _private: () })?;
        self.state.assign_business_path(self.id, business);
        Ok(())
    }

    /// End the ordinary business stream's ownership of its allocated path.
    pub fn release_business(&mut self) {
        self.state.release_business_stream(self.id);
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
}

/// Pending STREAM work is ordered globally but indexed by the path that may send it.
#[derive(Default)]
struct PendingStreamsQueue {
    unassigned: BTreeSet<PendingStream>,
    member_control: BTreeSet<PendingStream>,
    assigned: Vec<PathSenders>,
    sequence: u64,
}

struct PathSenders {
    path: PathId,
    // A send half keeps its path between writes and after the business lease ends.
    senders: usize,
    pending: BTreeSet<PendingStream>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PendingStream {
    order: PendingOrder,
    id: StreamId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PendingOrder {
    /// Higher priority first, then the least recently scheduled at this priority.
    Ready(i32, Reverse<u64>),
    /// With fairness disabled the most recently interrupted eligible stream continues first.
    Interrupted(u64),
}

impl PendingStreamsQueue {
    fn lane(&self, path: PathId) -> Option<&PathSenders> {
        self.assigned.iter().find(|lane| lane.path == path)
    }

    fn entries(&mut self, path: Option<PathId>) -> &mut BTreeSet<PendingStream> {
        match path {
            None => &mut self.unassigned,
            Some(path) => {
                &mut self
                    .assigned
                    .iter_mut()
                    .find(|lane| lane.path == path)
                    .expect("assigned send half owns a path queue")
                    .pending
            }
        }
    }

    fn assign(&mut self, stream: &mut Send, path: Option<PathId>) {
        if stream.member_control || stream.path == path || stream.is_reset() {
            return;
        }
        if let Some(entry) = stream.queued {
            self.entries(stream.path).remove(&entry);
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
                });
            }
        }
        if let Some(entry) = stream.queued {
            self.entries(path).insert(entry);
        }
    }

    fn push(&mut self, id: StreamId, stream: &mut Send, resumed: bool) {
        if stream.queued.is_some() {
            return;
        }
        self.sequence += 1;
        let entry = PendingStream {
            order: if resumed {
                PendingOrder::Interrupted(self.sequence)
            } else {
                PendingOrder::Ready(stream.priority, Reverse(self.sequence))
            },
            id,
        };
        if stream.member_control {
            self.member_control.insert(entry);
        } else {
            self.entries(stream.path).insert(entry);
        }
        stream.queued = Some(entry);
    }

    fn remove(&mut self, stream: &mut Send) {
        if let Some(entry) = stream.queued.take() {
            if stream.member_control {
                self.member_control.remove(&entry);
            } else {
                self.entries(stream.path).remove(&entry);
            }
        }
    }

    fn pop_member_control(&mut self, allow_unassigned: bool) -> Option<PendingStream> {
        if allow_unassigned { self.member_control.pop_last() } else { None }
    }

    fn can_send(&self, path: PathId, allow_unassigned: bool) -> bool {
        (allow_unassigned && !(self.unassigned.is_empty() && self.member_control.is_empty()))
            || self.lane(path).is_some_and(|lane| !lane.pending.is_empty())
    }

    fn pop(&mut self, path: PathId, allow_unassigned: bool) -> Option<PendingStream> {
        let assigned = self.assigned.iter_mut().find(|lane| lane.path == path);
        let Some(lane) = assigned else {
            return if allow_unassigned {
                self.unassigned.pop_last()
            } else {
                None
            };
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
                .map(|lane| lane.pending.len())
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
    /// Shared terminal receive offsets or wire credit changed.
    MemberTerminalCredit,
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

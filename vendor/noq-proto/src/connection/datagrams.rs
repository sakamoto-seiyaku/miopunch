use alloc::collections::VecDeque;

use bytes::Bytes;
use thiserror::Error;
use tracing::{debug, trace};

use super::Connection;
use crate::{
    FrameStats, TransportError,
    connection::PacketBuilder,
    frame::{Datagram, FrameStruct},
};

/// API to control datagram traffic
pub struct Datagrams<'a> {
    pub(super) conn: &'a mut Connection,
}

impl Datagrams<'_> {
    /// Queue an unreliable, unordered datagram for immediate transmission
    ///
    /// If `drop` is true, previously queued datagrams which are still unsent may be discarded to
    /// make space for this datagram, in order of oldest to newest. If `drop` is false, and there
    /// isn't enough space due to previously queued datagrams, this function will return
    /// `SendDatagramError::Blocked`. `Event::DatagramsUnblocked` will be emitted once datagrams
    /// have been sent.
    ///
    /// Returns `Err` iff a `len`-byte datagram cannot currently be sent.
    pub fn send(&mut self, data: Bytes, drop: bool) -> Result<(), SendDatagramError> {
        self.send_inner(data, drop, None)
    }

    /// Enqueue a retractable normal-priority datagram without evicting older frames.
    pub fn send_normal(&mut self, data: Bytes, tag: u64) -> Result<(), SendDatagramError> {
        self.send_inner(data, false, Some((tag, usize::MAX)))
    }

    /// As send_normal, with an additional frame ceiling for a paced writer.
    /// Full queues return the original Bytes and arm DatagramsUnblocked.
    pub fn send_normal_bounded(
        &mut self,
        data: Bytes,
        tag: u64,
        max_pending: core::num::NonZeroUsize,
    ) -> Result<(), SendDatagramError> {
        self.send_inner(data, false, Some((tag, max_pending.get())))
    }

    /// FIFO head tag, live frames, charged bytes and cumulative packetized
    /// normal payload bytes (wrapping). Only the head is a retirement fence:
    /// retire the strictly earlier prefix in admission order, not numeric order.
    pub fn normal_backlog(&self) -> (Option<u64>, usize, usize, u64) {
        let state = &self.conn.datagrams;
        (
            state.normal.front().map(|(tag, _)| *tag),
            state.normal.len(),
            state.normal_bytes,
            state.normal_packetized,
        )
    }

    /// Remove matching normal datagrams that have not yet been packetized.
    pub fn purge_datagrams_by_tag(&mut self, tag: u64) -> usize {
        self.purge_datagrams_by_tags(&[tag])
    }

    /// Retract all fragments of selected tags in one pass, leaving high traffic alone.
    pub fn purge_datagrams_by_tags(&mut self, tags: &[u64]) -> usize {
        if tags.is_empty() || self.conn.datagrams.normal.is_empty() {
            return 0;
        }
        let state = &mut self.conn.datagrams;
        let n = if let [tag] = tags {
            state.purge_normal(|queued, _| queued == *tag)
        } else {
            let selected: crate::FxHashSet<_> = tags.iter().copied().collect();
            state.purge_normal(|queued, _| selected.contains(&queued))
        };
        if n != 0 && core::mem::take(&mut self.conn.datagrams.send_blocked) {
            self.conn.events.push_back(super::Event::DatagramsUnblocked);
        }
        n
    }

    fn send_inner(
        &mut self,
        data: Bytes,
        drop: bool,
        tag: Option<(u64, usize)>,
    ) -> Result<(), SendDatagramError> {
        if self.conn.config.datagram_receive_buffer_size.is_none() {
            return Err(SendDatagramError::Disabled);
        }
        let max = self
            .conn
            .reconcile_datagram_budget()
            .ok_or(SendDatagramError::UnsupportedByPeer)?;
        let send_buffer_size = self.conn.config.datagram_send_buffer_size;
        if data.len() > Ord::min(max, send_buffer_size) {
            return Err(SendDatagramError::TooLarge);
        }
        if let Some((tag, max_pending)) = tag {
            if self.conn.datagrams.normal.len() >= max_pending {
                self.conn.datagrams.send_blocked = true;
                return Err(SendDatagramError::Blocked(data));
            }
            return self
                .conn
                .datagrams
                .enqueue_normal(data, tag, send_buffer_size);
        }
        if drop {
            self.conn
                .datagrams
                .make_space_for(data.len(), send_buffer_size);
        } else if !self
            .conn
            .datagrams
            .has_send_buffer_space(data.len(), send_buffer_size)
        {
            self.conn.datagrams.send_blocked = true;
            return Err(SendDatagramError::Blocked(data));
        }
        self.conn.datagrams.outgoing.push_back(Datagram { data });
        Ok(())
    }

    /// Queue many unreliable, unordered datagrams for transmission in a single call.
    ///
    /// This is the batch analogue of [`Self::send`], avoiding repeated connection checks.
    ///
    /// The batch is rejected atomically with the [`TooLarge`] error if any datagram
    /// in the batch is too large.
    ///
    /// `drop` selects the backpressure behaviour, matching [`Self::send`]:
    ///
    /// - `drop = true` drops the oldest queued datagrams to make room, so every element is queued
    ///   and `Ok(datagrams.len())` is returned.
    /// - `drop = false` queues elements until the send buffer is full, then stops and returns
    ///   `Ok(n)` for the `n` elements queued. The remaining elements are the caller's to retry once
    ///   space frees up.
    ///
    /// Returns `Err` if datagrams are unsupported by the peer or disabled locally.
    ///
    /// [`TooLarge`]: SendDatagramError::TooLarge
    pub fn send_many(
        &mut self,
        datagrams: &[Bytes],
        drop: bool,
    ) -> Result<usize, SendDatagramError> {
        if self.conn.config.datagram_receive_buffer_size.is_none() {
            return Err(SendDatagramError::Disabled);
        }
        let max = self
            .conn
            .reconcile_datagram_budget()
            .ok_or(SendDatagramError::UnsupportedByPeer)?;
        let send_buffer_size = self.conn.config.datagram_send_buffer_size;
        if datagrams
            .iter()
            .any(|data| data.len() > Ord::min(max, send_buffer_size))
        {
            return Err(SendDatagramError::TooLarge);
        }

        let mut queued = 0usize;
        for data in datagrams {
            if drop {
                self.conn
                    .datagrams
                    .make_space_for(data.len(), send_buffer_size);
            } else if !self
                .conn
                .datagrams
                .has_send_buffer_space(data.len(), send_buffer_size)
            {
                self.conn.datagrams.send_blocked = true;
                break;
            }
            self.conn
                .datagrams
                .outgoing
                .push_back(Datagram { data: data.clone() });
            queued += 1;
        }

        Ok(queued)
    }

    /// Compute the maximum size of datagrams that may be passed to `send_datagram`
    ///
    /// Returns `None` if datagrams are unsupported by the peer or disabled locally.
    ///
    /// This may change over the lifetime of a connection according to variation in the path MTU
    /// estimate. The peer can also enforce an arbitrarily small fixed limit, but if the peer's
    /// limit is large this is guaranteed to be a little over a kilobyte at minimum.
    ///
    /// Not necessarily the maximum size of received datagrams.
    ///
    /// When multipath is enabled, this is calculated using the smallest MTU across all
    /// available paths.
    pub fn max_size(&self) -> Option<usize> {
        self.conn.datagram_payload_budget()
    }

    /// Receive an unreliable, unordered datagram
    pub fn recv(&mut self) -> Option<Bytes> {
        self.conn.datagrams.recv()
    }

    /// Drain up to `out.len()` buffered datagrams into `out`, in arrival order.
    ///
    /// This is the batch analogue of [`Self::recv`]: a single call takes many
    /// datagrams at once. `out` is filled from the front and overwritten in place;
    /// pass a slice of empty `Bytes` sized to the batch you want. Returns the number
    /// of datagrams written, which may be less than `out.len()` if fewer are buffered
    /// (0 if none). Any remaining datagrams stay queued for the next call.
    pub fn recv_many(&mut self, out: &mut [Bytes]) -> usize {
        self.conn.datagrams.recv_many(out)
    }

    /// Bytes available in the outgoing datagram buffer
    ///
    /// When greater than zero, [`send`](Self::send)ing a datagram of at most this size is
    /// guaranteed not to cause older datagrams to be dropped.
    pub fn send_buffer_space(&self) -> usize {
        self.conn
            .config
            .datagram_send_buffer_size
            .saturating_sub(self.conn.datagrams.outgoing.memory_used())
            .saturating_sub(self.conn.datagrams.normal_bytes)
            .saturating_sub(size_of::<Datagram>())
    }
}

impl Connection {
    fn datagram_payload_budget(&self) -> Option<usize> {
        // We use the conservative overhead bound for any packet number, reducing the budget by at
        // most 3 bytes, so that PN size fluctuations don't cause users sending maximum-size
        // datagrams to suffer avoidable packet loss.
        let max_size =
            self.current_mtu() as usize - self.predict_1rtt_overhead_no_pn() - Datagram::SIZE_BOUND;
        let limit = self
            .peer_params
            .max_datagram_frame_size?
            .into_inner()
            .saturating_sub(Datagram::SIZE_BOUND as u64);
        Some(limit.min(max_size as u64) as usize)
    }

    // Path membership, CID overhead and the peer limit can all change without
    // loss detection. Scan only on a decrease, never against a packet's tail.
    pub(super) fn reconcile_datagram_budget(&mut self) -> Option<usize> {
        let budget = self.datagram_payload_budget()?;
        let previous = core::mem::replace(&mut self.datagrams.payload_budget, budget);
        if budget < previous
            && self.datagrams.drop_oversized(budget)
            && core::mem::take(&mut self.datagrams.send_blocked)
        {
            self.events.push_back(super::Event::DatagramsUnblocked);
        }
        Some(budget)
    }
}

#[derive(Default)]
pub(super) struct DatagramState {
    pub(super) incoming: DatagramBuffer,
    pub(super) outgoing: DatagramBuffer,
    normal: VecDeque<(u64, Datagram)>,
    normal_bytes: usize,
    normal_packetized: u64,
    payload_budget: usize,
    high_burst: u8,
    pub(super) send_blocked: bool,
}

impl DatagramState {
    pub(super) fn received(
        &mut self,
        datagram: Datagram,
        window: &Option<usize>,
    ) -> Result<bool, TransportError> {
        let window = match window {
            None => {
                return Err(TransportError::PROTOCOL_VIOLATION(
                    "unexpected DATAGRAM frame",
                ));
            }
            Some(x) => *x,
        };

        let size_with_overhead = datagram.data.len() + size_of::<Datagram>();

        if size_with_overhead > window {
            return Err(TransportError::PROTOCOL_VIOLATION("oversized datagram"));
        }

        let was_empty = self.incoming.is_empty();
        while self.incoming.memory_used() + size_with_overhead > window {
            debug!("dropping stale datagram");
            self.recv();
        }

        self.incoming.push_back(datagram);
        Ok(was_empty)
    }

    fn enqueue_normal(
        &mut self,
        data: Bytes,
        tag: u64,
        limit: usize,
    ) -> Result<(), SendDatagramError> {
        let cost = data.len() + size_of::<(u64, Datagram)>();
        if cost > limit / 2 {
            return Err(SendDatagramError::TooLarge);
        }
        if self.normal_bytes > limit / 2 - cost || !self.has_send_buffer_space(cost, limit) {
            self.send_blocked = true;
            return Err(SendDatagramError::Blocked(data));
        }
        self.normal_bytes += cost;
        self.normal.push_back((tag, Datagram { data }));
        Ok(())
    }

    fn purge_normal(&mut self, mut matches: impl FnMut(u64, &Datagram) -> bool) -> usize {
        let before = self.normal.len();
        self.normal.retain(|(tag, frame)| {
            if matches(*tag, frame) {
                self.normal_bytes -= frame.data.len() + size_of::<(u64, Datagram)>();
                false
            } else {
                true
            }
        });
        before - self.normal.len()
    }

    fn pop_normal(&mut self) -> Option<Datagram> {
        let (_, frame) = self.normal.pop_front()?;
        self.normal_bytes -= frame.data.len() + size_of::<(u64, Datagram)>();
        Some(frame)
    }

    fn normal_turn(&self) -> bool {
        !self.normal.is_empty() && (self.outgoing.is_empty() || self.high_burst >= 8)
    }

    pub(super) fn next_frame(&self) -> Option<&Datagram> {
        if self.normal_turn() {
            self.normal.front().map(|(_, frame)| frame)
        } else {
            self.outgoing.queue.front()
        }
    }

    fn take_frame(&mut self, space: usize) -> Option<Datagram> {
        if self.next_frame()?.size(true) > space {
            return None;
        }
        if self.normal_turn() {
            self.high_burst = 0;
            let frame = self.pop_normal()?;
            self.normal_packetized = self.normal_packetized.wrapping_add(frame.data.len() as u64);
            Some(frame)
        } else {
            self.high_burst = if self.normal.is_empty() {
                0
            } else {
                self.high_burst + 1
            };
            self.outgoing.pop_front()
        }
    }

    fn make_space_for(&mut self, datagram_len: usize, send_buffer_size: usize) {
        while !self.has_send_buffer_space(datagram_len, send_buffer_size) {
            let Some(prev) = self.pop_normal().or_else(|| self.outgoing.pop_front()) else {
                break;
            };
            trace!(len = prev.data.len(), "dropping outgoing datagram");
        }
    }

    fn has_send_buffer_space(&self, datagram_len: usize, send_buffer_size: usize) -> bool {
        let Some(total) = self
            .outgoing
            .memory_used()
            .saturating_add(self.normal_bytes)
            .checked_add(datagram_len)
        else {
            return false;
        };

        total <= send_buffer_size
    }

    /// Discard outgoing datagrams with a payload larger than `max_payload` bytes
    ///
    /// Returns whether any datagrams were dropped.
    ///
    /// Used to ensure that reductions in MTU don't get us stuck in a state where we have a datagram
    /// queued but can't send it.
    fn drop_oversized(&mut self, max_payload: usize) -> bool {
        let mut dropped_any = self.purge_normal(|_, d| d.data.len() > max_payload) != 0;
        self.outgoing.queue.retain(|datagram| {
            let result = datagram.data.len() <= max_payload;
            if !result {
                trace!(
                    "dropping {} byte datagram violating {} byte limit",
                    datagram.data.len(),
                    max_payload
                );
                self.outgoing.payload_bytes -= datagram.data.len();
                dropped_any = true;
            }
            result
        });
        dropped_any
    }

    /// Attempt to write a datagram frame into `buf`, consuming it from `self.outgoing`
    ///
    /// Returns whether a frame was written. At most `max_size` bytes will be written, including
    /// framing.
    pub(super) fn write<'a, 'b>(
        &mut self,
        buf: &mut PacketBuilder<'a, 'b>,
        stat: &mut FrameStats,
    ) -> bool {
        let Some(datagram) = self.take_frame(buf.frame_space_remaining()) else {
            return false;
        };

        buf.write_frame(datagram, stat);
        true
    }

    pub(super) fn recv(&mut self) -> Option<Bytes> {
        let x = self.incoming.pop_front()?.data;
        Some(x)
    }

    /// Drain up to `out.len()` buffered datagrams into `out`, in arrival order.
    ///
    /// Returns the number of datagrams written into `out` (which may be less than
    /// `out.len()` if fewer are buffered). Remaining datagrams stay queued.
    pub(super) fn recv_many(&mut self, out: &mut [Bytes]) -> usize {
        let n = out.len().min(self.incoming.len());
        for (i, d) in self.incoming.drain_front(n).enumerate() {
            out[i] = d.data;
        }
        n
    }
}

#[derive(Default)]
pub(super) struct DatagramBuffer {
    queue: VecDeque<Datagram>,
    payload_bytes: usize,
}

impl DatagramBuffer {
    fn push_back(&mut self, datagram: Datagram) {
        self.payload_bytes += datagram.data.len();
        self.queue.push_back(datagram);
    }

    fn pop_front(&mut self) -> Option<Datagram> {
        let datagram = self.queue.pop_front()?;
        self.payload_bytes -= datagram.data.len();
        Some(datagram)
    }

    fn memory_used(&self) -> usize {
        self.payload_bytes
            .saturating_add(self.queue.len() * size_of::<Datagram>())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn len(&self) -> usize {
        self.queue.len()
    }

    /// Removes and returns the first `n` datagrams, in arrival order.
    fn drain_front(&mut self, n: usize) -> impl Iterator<Item = Datagram> + '_ {
        let payload_bytes = &mut self.payload_bytes;
        self.queue.drain(..n).inspect(|datagram| {
            *payload_bytes -= datagram.data.len();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "rustls", any(feature = "aws-lc-rs", feature = "ring")))]
    #[test]
    fn smaller_path_and_black_hole_reconcile_both_turns_before_packetization() {
        use crate::{
            ConnectionId, Event, INITIAL_MTU, PathAbandonReason, PathId, cid_queue::CidQueue,
            connection::mtud::MtuDiscovery,
        };
        use alloc::{sync::Arc, vec};

        for replacement in [true, false] {
            for normal_first in [true, false] {
                let (now, mut conn) = crate::tests::established_test_connection();
                let original = PathId::ZERO;
                conn.path_data_mut(original).mtud =
                    MtuDiscovery::disabled(INITIAL_MTU, INITIAL_MTU);
                let limit = conn.datagrams().max_size().unwrap();
                conn.path_data_mut(original).mtud = MtuDiscovery::disabled(1450, INITIAL_MTU);
                let old = conn.datagrams().max_size().unwrap();
                assert!(old > limit + 1);

                let lengths = [old, 2, limit + 1, limit - 1, limit];
                let normal_cost =
                    lengths.iter().sum::<usize>() + lengths.len() * size_of::<(u64, Datagram)>();
                Arc::make_mut(&mut conn.config).datagram_send_buffer_size(normal_cost * 2);
                for len in lengths {
                    conn.datagrams()
                        .send_normal(Bytes::from(vec![1; len]), 7)
                        .unwrap();
                    conn.datagrams()
                        .send(Bytes::from(vec![2; len]), false)
                        .unwrap();
                }
                assert!(matches!(
                    conn.datagrams().send_normal(Bytes::new(), 8),
                    Err(SendDatagramError::Blocked(_))
                ));
                conn.datagrams.high_burst = if normal_first { 8 } else { 0 };

                let path = if replacement {
                    let path = PathId::from(1u32);
                    // A distinct path ID on the validated tuple starts with
                    // fresh MTU state. Keep CID overhead identical.
                    let addr = conn.path_data(original).network_path;
                    let len = conn.remote_cids[&original].active().len();
                    conn.remote_cids
                        .insert(path, CidQueue::new(ConnectionId::new(&vec![42; len])));
                    conn.create_path(path, addr, now, None);
                    conn.abandon_path(now, original, PathAbandonReason::UnusableAfterNetworkChange);
                    path
                } else {
                    let mtud = &mut conn.path_data_mut(original).mtud;
                    for pn in [1, 3, 5, 7] {
                        mtud.on_non_probe_lost(pn, 1450);
                    }
                    assert!(mtud.black_hole_detected(now));
                    original
                };

                assert_eq!(conn.datagrams().max_size(), Some(limit));
                let availability = conn.scheduling_availability();
                let scheduling = conn.scheduling_info(path, availability);
                assert!(scheduling.may_send_data);
                for _ in 0..2 {
                    assert!(conn.can_send_1rtt(path, 64, &scheduling).other);
                }
                assert_eq!(
                    conn.events
                        .iter()
                        .filter(|e| matches!(e, Event::DatagramsUnblocked))
                        .count(),
                    1
                );
                let retained = 2 * (2 * limit + 1)
                    + 3 * (size_of::<Datagram>() + size_of::<(u64, Datagram)>());
                assert_eq!(
                    conn.datagrams().send_buffer_space(),
                    normal_cost * 2 - retained - size_of::<Datagram>()
                );
                let state = &mut conn.datagrams;
                assert!(!state.send_blocked);
                assert_eq!(state.outgoing.payload_bytes, 2 * limit + 1);
                assert_eq!(
                    state.normal_bytes,
                    2 * limit + 1 + 3 * size_of::<(u64, Datagram)>()
                );
                let mut lanes = [vec![], vec![]];
                assert_eq!(state.normal_turn(), normal_first);
                while let Some(frame) = state.next_frame() {
                    let space = frame.size(true);
                    assert!(state.take_frame(space - 1).is_none());
                    let data = state.take_frame(space).unwrap().data;
                    lanes[usize::from(data[0] - 1)].push(data.len());
                }
                for lane in lanes {
                    assert_eq!(lane, [2, limit - 1, limit]);
                }
                assert_eq!((state.normal_bytes, state.outgoing.payload_bytes), (0, 0));
            }
        }
    }

    #[cfg(all(feature = "rustls", any(feature = "aws-lc-rs", feature = "ring")))]
    #[test]
    fn bounded_fifo_tracks_partial_groups_and_bulk_recall() {
        let (_, mut conn) = crate::tests::established_test_connection();
        let data = Bytes::from_static(b"vn");
        for tag in [7, 7, 9, 6, 6] {
            conn.datagrams().send_normal(data.clone(), tag).unwrap();
        }
        conn.datagrams()
            .send(Bytes::from_static(b"di"), false)
            .unwrap();
        let limit = core::num::NonZeroUsize::new(5).unwrap();
        assert_eq!(
            conn.datagrams()
                .send_normal_bounded(data.clone(), 10, limit),
            Err(SendDatagramError::Blocked(data.clone()))
        );
        assert_eq!(conn.datagrams().purge_datagrams_by_tags(&[1, 2]), 0);
        assert!(conn.datagrams.send_blocked);
        assert_eq!(conn.datagrams().purge_datagrams_by_tags(&[9, 6, 9]), 3);
        assert!(!conn.datagrams.send_blocked);
        assert_eq!(conn.datagrams.take_frame(64).unwrap().data.as_ref(), b"di");
        let cost = data.len() + size_of::<(u64, Datagram)>();
        assert_eq!(conn.datagrams().normal_backlog(), (Some(7), 2, cost * 2, 0));
        assert_eq!(conn.datagrams.take_frame(64).unwrap().data, data);
        assert_eq!(conn.datagrams().normal_backlog(), (Some(7), 1, cost, 2));
        assert_eq!(conn.datagrams.take_frame(64).unwrap().data, data);
        assert_eq!(conn.datagrams().normal_backlog(), (None, 0, 0, 4));
    }

    #[test]
    fn vn_backlog_reserves_admission_and_gets_a_turn_after_eight_high_frames() {
        let mut state = DatagramState::default();
        let limit = 1024;
        while state
            .enqueue_normal(Bytes::from_static(b"VN"), 1, limit)
            .is_ok()
        {}
        assert!(state.normal_bytes <= limit / 2);
        for i in 0..9 {
            assert!(state.has_send_buffer_space(2, limit));
            state.outgoing.push_back(Datagram {
                data: Bytes::from_static(if i % 2 == 0 { b"DI" } else { b"DS" }),
            });
        }
        assert!(state.take_frame(1).is_none());
        for i in 0..8 {
            assert_eq!(
                state.take_frame(64).unwrap().data.as_ref(),
                if i % 2 == 0 { b"DI" } else { b"DS" }
            );
        }
        assert_eq!(state.take_frame(64).unwrap().data.as_ref(), b"VN");
    }

    #[test]
    fn retracting_one_tag_returns_only_its_capacity() {
        let mut state = DatagramState::default();
        let cost = 1 + size_of::<(u64, Datagram)>();
        for tag in [7, 9] {
            state
                .enqueue_normal(Bytes::from_static(b"x"), tag, cost * 4)
                .unwrap();
        }
        assert!(matches!(
            state.enqueue_normal(Bytes::new(), 3, cost * 4),
            Err(SendDatagramError::Blocked(_))
        ));
        assert_eq!(state.purge_normal(|tag, _| tag == 7), 1);
        assert_eq!(state.normal_bytes, cost);
        state
            .enqueue_normal(Bytes::from_static(b"y"), 3, cost * 4)
            .unwrap();
        assert_eq!(state.normal.front().unwrap().0, 9);
    }

    #[test]
    fn make_space_for_accounts_for_new_datagram() {
        let mut state = DatagramState::default();
        state.outgoing.push_back(Datagram {
            data: Bytes::from_static(&[0; 7]),
        });
        state.outgoing.push_back(Datagram {
            data: Bytes::from_static(&[0; 2]),
        });

        state.make_space_for(4, 10 + 2 * size_of::<Datagram>());

        assert_eq!(state.outgoing.queue.len(), 1);
        assert_eq!(state.outgoing.queue[0].data.len(), 2);
        assert_eq!(state.outgoing.payload_bytes, 2);
    }

    #[test]
    fn make_space_for_handles_overflowing_capacity_check() {
        let mut state = DatagramState::default();
        state.outgoing.queue.push_back(Datagram {
            data: Bytes::from_static(&[0]),
        });
        state.outgoing.payload_bytes = usize::MAX - 1;

        state.make_space_for(2, usize::MAX);

        assert!(state.outgoing.is_empty());
        assert_eq!(state.outgoing.payload_bytes, usize::MAX - 2);
    }

    #[test]
    fn empty_frame_flood_limit() {
        let mut state = DatagramState::default();
        let datagram = Datagram { data: Bytes::new() };
        let window = 100;
        loop {
            let initial_count = state.incoming.queue.len();
            state.received(datagram.clone(), &Some(window)).unwrap();
            assert!(state.incoming.queue.len() * size_of::<Datagram>() <= window);
            if state.incoming.queue.len() == initial_count {
                // Datagrams are getting dropped
                break;
            }
        }
    }
}

/// Errors that can arise when sending a datagram
#[derive(Debug, Error, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum SendDatagramError {
    /// The peer does not support receiving datagram frames
    #[error("datagrams not supported by peer")]
    UnsupportedByPeer,
    /// Datagram support is disabled locally
    #[error("datagram support disabled")]
    Disabled,
    /// The datagram is larger than the connection can currently accommodate
    ///
    /// Indicates that the path MTU minus overhead or the limit advertised by the peer has been
    /// exceeded.
    #[error("datagram too large")]
    TooLarge,
    /// Send would block
    #[error("datagram send blocked")]
    Blocked(Bytes),
}

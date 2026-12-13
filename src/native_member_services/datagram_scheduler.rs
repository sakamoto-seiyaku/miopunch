//! Single pre-encryption DATAGRAM writer for a member connection.

use std::{
    any::Any,
    collections::VecDeque,
    future::{Future, poll_fn},
    io,
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::Poll,
    time::Instant,
};

use bytes::Bytes;
use miocube_core::virtual_network::fragment::SchedulingKey;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_NORMAL_QUEUE_PACKETS: usize = 128;
pub(crate) const MAX_NORMAL_QUEUE_BYTES: usize = 256 * 1024;
pub(crate) const MAX_HIGH_PRIORITY_QUEUE_PACKETS: usize = 64;
pub(crate) const HIGH_PRIORITY_BURST_LIMIT: usize = 8;

/// No sample is distinct from a sampled, empty recall queue.
#[derive(Clone, Copy)]
pub(crate) enum Recall {
    Unobserved,
    Oldest(Option<u64>),
}

pub(crate) trait DatagramSink: Send + Sync + 'static {
    fn is_closed(&self) -> bool {
        false
    }
    fn max_datagram_size(&self) -> Option<usize>;
    /// Return the original bytes on pressure. None means admitted.
    fn try_send(
        &self,
        data: Bytes,
        _normal: Option<(u64, NonZeroUsize)>,
    ) -> Result<(Option<Bytes>, Recall), String> {
        Ok((Some(data), Recall::Unobserved))
    }
    fn send_datagram_wait(
        &self,
        data: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
    fn send_normal(
        &self,
        data: Bytes,
        tag: u64,
        limit: NonZeroUsize,
    ) -> Pin<Box<dyn Future<Output = Result<Recall, String>> + Send + '_>>;
    /// FIFO head and wrapping cumulative packetized payload bytes.
    fn normal_backlog(&self) -> Option<(Option<u64>, u64)> {
        None
    }
    fn purge_normal(&self, tags: &[u64]);
}

impl DatagramSink for iroh::endpoint::Connection {
    fn is_closed(&self) -> bool {
        self.close_reason().is_some()
    }

    fn max_datagram_size(&self) -> Option<usize> {
        iroh::endpoint::Connection::max_datagram_size(self)
    }

    fn try_send(
        &self,
        data: Bytes,
        normal: Option<(u64, NonZeroUsize)>,
    ) -> Result<(Option<Bytes>, Recall), String> {
        self.try_send_datagram_non_evicting(data, normal)
            .map(|(bytes, head)| (bytes, Recall::Oldest(head)))
            .map_err(|error| error.to_string())
    }

    fn send_datagram_wait(
        &self,
        data: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            iroh::endpoint::Connection::send_datagram_wait(self, data)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn send_normal(
        &self,
        data: Bytes,
        tag: u64,
        limit: NonZeroUsize,
    ) -> Pin<Box<dyn Future<Output = Result<Recall, String>> + Send + '_>> {
        Box::pin(async move {
            let wait = self.send_normal_datagram_wait_bounded(data, tag, limit);
            tokio::pin!(wait);
            poll_fn(|cx| wait.as_mut().poll_with_oldest(cx))
                .await
                .map(Recall::Oldest)
                .map_err(|error| error.to_string())
        })
    }

    fn normal_backlog(&self) -> Option<(Option<u64>, u64)> {
        let (head, _, _, drained) = self.normal_datagram_backlog();
        Some((head, drained))
    }

    fn purge_normal(&self, tags: &[u64]) {
        self.purge_datagrams_by_tags(tags);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchedulerStats {
    pub high_priority_sent: u64,
    pub high_priority_dropped: u64,
    pub normal_sent: u64,
    pub normal_dropped_queue_full: u64,
    pub normal_purged_revoked: u64,
    pub normal_cancelled_inflight: u64,
    pub normal_dropped_for_priority: u64,
    pub normal_queued_packets: usize,
    pub normal_queued_bytes: usize,
}

type SendTag = Box<dyn Any + Send + Sync>;

struct Packet {
    id: u64,
    frames: std::vec::IntoIter<Bytes>,
    tag: SendTag,
    charge: usize,
    admitted: usize,
    polling: bool,
}

struct Flow {
    key: SchedulingKey,
    // The usual single-packet turn needs no per-flow allocation.
    head: Packet,
    tail: VecDeque<Packet>,
}

struct Receipt {
    id: u64,
    tag: SendTag,
    bytes: usize,
}

enum ScheduledFrame {
    High(Bytes),
    Normal(u64, Bytes, NonZeroUsize),
}

#[cfg(feature = "miocube-test-hooks")]
struct TestPressure {
    sender: ServiceDatagramSender,
    desktop: Vec<Vec<u8>>,
}

#[derive(Default)]
struct Queue {
    high: VecDeque<Bytes>,
    normal: VecDeque<Flow>,
    reserved_packets: usize,
    reserved_bytes: usize,
    admitted_bytes: usize,
    drain_sample: Option<(Instant, u64)>,
    ceiling: usize,
    high_in_flight: bool,
    in_flight: Option<Packet>,
    stats: SchedulerStats,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    test_budget: Option<usize>,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    observed_sends: std::collections::HashMap<std::any::TypeId, u64>,
    #[cfg(feature = "miocube-test-hooks")]
    test_pressure: Option<TestPressure>,
    normal_generation: u64,
    next_tag: u64,
    admitted: VecDeque<Receipt>,
}

impl Queue {
    fn fits(&self, bytes: usize) -> bool {
        self.stats.normal_queued_packets + self.reserved_packets + self.admitted.len()
            < MAX_NORMAL_QUEUE_PACKETS
            && bytes
                <= MAX_NORMAL_QUEUE_BYTES
                    - self.stats.normal_queued_bytes
                    - self.reserved_bytes
                    - self.admitted_bytes
    }

    fn enqueue(&mut self, frames: Vec<Bytes>, charge: usize, key: SchedulingKey, tag: SendTag) {
        self.next_tag = self
            .next_tag
            .checked_add(1)
            .expect("datagram tag exhausted");
        self.stats.normal_queued_packets += 1;
        self.stats.normal_queued_bytes += charge;
        let packet = Packet {
            id: self.next_tag,
            frames: frames.into_iter(),
            tag,
            charge,
            admitted: 0,
            polling: false,
        };
        if let Some(flow) = self.normal.iter_mut().find(|flow| flow.key == key) {
            flow.tail.push_back(packet);
        } else {
            self.normal.push_back(Flow {
                key,
                head: packet,
                tail: VecDeque::new(),
            });
        }
    }

    fn pop(&mut self, consecutive_high: &mut usize) -> Option<ScheduledFrame> {
        if ((self.normal.is_empty() && self.in_flight.is_none())
            || *consecutive_high < HIGH_PRIORITY_BURST_LIMIT)
            && let Some(bytes) = self.high.pop_front()
        {
            *consecutive_high = (*consecutive_high + 1).min(HIGH_PRIORITY_BURST_LIMIT);
            self.high_in_flight = true;
            return Some(ScheduledFrame::High(bytes));
        }
        if self.in_flight.is_none() {
            let mut flow = self.normal.pop_front()?;
            self.in_flight = Some(flow.head);
            if let Some(next) = flow.tail.pop_front() {
                flow.head = next;
                self.normal.push_back(flow);
            }
        }
        *consecutive_high = 0;
        let packet = self.in_flight.as_mut().unwrap();
        packet.polling = true;
        Some(ScheduledFrame::Normal(
            packet.id,
            packet.frames.next().unwrap(),
            NonZeroUsize::new(self.ceiling.max(2)).unwrap(),
        ))
    }

    // Only the FIFO prefix is safe to forget. A round-robin turn can admit
    // smaller numeric IDs after larger ones. The active group stays separate.
    fn retire(&mut self, recall: Recall) {
        let Recall::Oldest(head) = recall else {
            return;
        };
        if let Some(id) = head
            && self.in_flight.as_ref().is_none_or(|packet| packet.id != id)
            && self.admitted.front().is_none_or(|receipt| receipt.id != id)
            && !self.admitted.iter().any(|receipt| receipt.id == id)
        {
            return;
        }
        while self
            .admitted
            .front()
            .is_some_and(|receipt| Some(receipt.id) != head)
        {
            self.admitted_bytes -= self.admitted.pop_front().unwrap().bytes;
        }
        if head.is_none() {
            if let Some(packet) = &mut self.in_flight {
                packet.admitted = 0;
            }
        }
    }

    fn sample(&mut self, head: Option<u64>, drained: u64) {
        let now = Instant::now();
        self.retire(Recall::Oldest(head));
        if let Some((at, before)) = self.drain_sample {
            let elapsed = now.duration_since(at).as_secs_f64();
            if elapsed < 0.005 {
                return;
            }
            // Roughly four milliseconds of full-size service, bounded even
            // after a burst. Two frames let a slow path keep making progress.
            self.ceiling = ((drained.wrapping_sub(before) as f64 * 0.004 / (1200.0 * elapsed))
                .ceil() as usize)
                .clamp(2, 32);
        }
        self.drain_sample = Some((now, drained));
    }

    fn settle(&mut self, success: bool, bytes: usize, recall: Recall) {
        let packet = self.in_flight.as_mut().unwrap();
        packet.polling = false;
        if success {
            packet.admitted += bytes;
            self.stats.normal_sent += 1;
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            if let Some(sent) = self.observed_sends.get_mut(&packet.tag.as_ref().type_id()) {
                *sent += 1;
            }
        }
        self.retire(recall);
        // A definitive loss dooms the rest of the group. Drop the unsent
        // suffix now, but retain any admitted prefix for later revocation.
        if !success || self.in_flight.as_ref().unwrap().frames.len() == 0 {
            let packet = self.in_flight.take().unwrap();
            self.stats.normal_queued_packets -= 1;
            self.stats.normal_queued_bytes -= packet.charge;
            if packet.admitted != 0 {
                self.admitted_bytes += packet.admitted;
                self.admitted.push_back(Receipt {
                    id: packet.id,
                    tag: packet.tag,
                    bytes: packet.admitted,
                });
            }
        }
    }
}

struct Writer {
    sink: Box<dyn DatagramSink>,
    queue: Mutex<Queue>,
    wake: Notify,
    high_ready: Notify,
    credit: Notify,
    shutdown: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct DatagramScheduler(Arc<HandleInner>);

/// A stream's datagram capability and its desktop senders borrow one writer
/// generation without retaining the scheduler or its connection.
#[derive(Clone, Default)]
pub(crate) struct DatagramLease(Weak<HandleInner>);

pub(crate) struct ServiceDatagramSender(Weak<HandleInner>);

impl DatagramLease {
    pub(crate) fn belongs_to(&self, scheduler: &DatagramScheduler) -> bool {
        self.0.ptr_eq(&Arc::downgrade(&scheduler.0))
    }

    pub(crate) fn sender(&self, min_size: usize) -> Option<ServiceDatagramSender> {
        let scheduler = DatagramScheduler(self.0.upgrade()?);
        (scheduler.max_datagram_size()? >= min_size).then(|| ServiceDatagramSender(self.0.clone()))
    }
}

impl ServiceDatagramSender {
    pub(crate) fn send(&self, bytes: &[u8]) -> io::Result<()> {
        let handle = self.0.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
        DatagramScheduler(handle).enqueue_high(bytes.len(), || Bytes::copy_from_slice(bytes))
    }

    pub(crate) fn send_owned(&self, bytes: Bytes) -> io::Result<()> {
        let handle = self.0.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
        DatagramScheduler(handle).enqueue_high_priority(bytes)
    }
}

struct HandleInner {
    writer: Arc<Writer>,
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        self.writer.shutdown.cancel();
    }
}

/// One packet reservation. A policy change invalidates pending reservations;
/// callers still recheck the grant under the normal VN submission fence.
pub(crate) struct NormalCredit {
    scheduler: DatagramScheduler,
    bytes: usize,
    generation: u64,
    consumed: bool,
}

impl Drop for NormalCredit {
    fn drop(&mut self) {
        if !self.consumed {
            let writer = &self.scheduler.0.writer;
            let mut queue = writer.queue.lock().unwrap();
            queue.reserved_packets -= 1;
            queue.reserved_bytes -= self.bytes;
            writer.credit.notify_waiters();
        }
    }
}

impl NormalCredit {
    pub(crate) fn submit<T: Any + Send + Sync>(
        mut self,
        frames: Vec<Bytes>,
        key: SchedulingKey,
        tag: T,
    ) -> io::Result<()> {
        let writer = &self.scheduler.0.writer;
        let mut queue = writer.queue.lock().unwrap();
        if writer.is_closed() || queue.normal_generation != self.generation {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let bytes = frames.iter().map(Bytes::len).sum::<usize>();
        if frames.is_empty() || bytes > self.bytes {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        queue.reserved_packets -= 1;
        queue.reserved_bytes -= self.bytes;
        self.consumed = true;
        queue.enqueue(frames, bytes, key, Box::new(tag));
        writer.wake.notify_one();
        if bytes < self.bytes {
            writer.credit.notify_waiters();
        }
        Ok(())
    }
}

impl DatagramScheduler {
    pub(crate) fn try_reserve_normal(&self, bytes: usize) -> io::Result<NormalCredit> {
        if !(1..=MAX_NORMAL_QUEUE_BYTES).contains(&bytes) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let writer = &self.0.writer;
        let mut queue = writer.queue.lock().unwrap();
        if writer.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if !queue.fits(bytes) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        queue.reserved_packets += 1;
        queue.reserved_bytes += bytes;
        Ok(NormalCredit {
            scheduler: self.clone(),
            bytes,
            generation: queue.normal_generation,
            consumed: false,
        })
    }

    pub(crate) async fn reserve_normal(&self, bytes: usize) -> io::Result<NormalCredit> {
        let writer = &self.0.writer;
        loop {
            let ready = writer.credit.notified();
            match self.try_reserve_normal(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            tokio::select! {
                _ = writer.shutdown.cancelled() => return Err(io::ErrorKind::BrokenPipe.into()),
                _ = ready => {}
            }
        }
    }

    pub(crate) fn lease(&self) -> DatagramLease {
        DatagramLease(Arc::downgrade(&self.0))
    }

    pub(super) fn shutdown(&self) {
        self.0.writer.shutdown.cancel();
    }

    #[cfg(test)]
    pub(crate) fn spawn<S: DatagramSink>(sink: S, cancel: CancellationToken) -> Self {
        Self::spawn_inner(sink, cancel, std::future::pending())
    }

    pub(super) fn spawn_for_connection(
        connection: iroh::endpoint::Connection,
        cancel: CancellationToken,
    ) -> Self {
        let closing = connection.clone();
        Self::spawn_inner(connection, cancel, async move {
            closing.closed().await;
        })
    }

    fn spawn_inner(
        sink: impl DatagramSink,
        cancel: CancellationToken,
        closed: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        // Connection closure must stop just this writer, not the caller's token.
        let writer = Arc::new(Writer {
            sink: Box::new(sink),
            queue: Mutex::default(),
            wake: Notify::new(),
            high_ready: Notify::new(),
            credit: Notify::new(),
            shutdown: cancel.child_token(),
        });
        let handle = Self(Arc::new(HandleInner {
            writer: writer.clone(),
        }));
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = writer.shutdown.cancelled() => {}
                _ = closed => {}
                _ = writer.run() => {}
            }
            writer.shutdown.cancel();
            let mut queue = writer.queue.lock().unwrap();
            queue.stats.high_priority_dropped +=
                queue.high.len() as u64 + u64::from(queue.high_in_flight);
            queue.high.clear();
            queue.high_in_flight = false;
            let mut ids: Vec<_> = queue.admitted.drain(..).map(|item| item.id).collect();
            if let Some(packet) = &queue.in_flight
                && packet.admitted > 0
            {
                ids.push(packet.id);
            }
            writer.purge(&ids);
            queue.admitted_bytes = 0;
            queue.normal.clear();
            queue.in_flight = None;
            queue.stats.normal_queued_packets = 0;
            queue.stats.normal_queued_bytes = 0;
        });
        handle
    }

    pub(crate) fn max_datagram_size(&self) -> Option<usize> {
        let writer = &self.0.writer;
        if writer.is_closed() {
            return None;
        }
        writer.max_datagram_size(&writer.queue.lock().unwrap())
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(crate) fn observe_test_send<T: Any>(&self, budget: usize) -> impl Fn() -> u64 + use<T> {
        let handle = self.clone();
        let mut queue = self.0.writer.queue.lock().unwrap();
        queue.test_budget = Some(budget);
        let kind = std::any::TypeId::of::<T>();
        let before = *queue.observed_sends.entry(kind).or_default();
        move || handle.0.writer.queue.lock().unwrap().observed_sends[&kind] - before
    }

    pub(crate) fn enqueue_high_priority(&self, bytes: Bytes) -> io::Result<()> {
        self.enqueue_high(bytes.len(), || bytes)
    }

    fn enqueue_high(&self, len: usize, bytes: impl FnOnce() -> Bytes) -> io::Result<()> {
        let writer = &self.0.writer;
        let closed = writer.is_closed();
        let limit = writer.sink.max_datagram_size();
        let mut queue = writer.queue.lock().unwrap();
        if closed || writer.shutdown.is_cancelled() {
            queue.stats.high_priority_dropped += 1;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "datagram writer closed",
            ));
        }
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        let limit = limit.map(|max| max.min(queue.test_budget.unwrap_or(max)));
        if limit.is_none_or(|max| len > max) {
            queue.stats.high_priority_dropped += 1;
            return Err(io::ErrorKind::Unsupported.into());
        }
        if queue.high.len() == MAX_HIGH_PRIORITY_QUEUE_PACKETS {
            queue.stats.high_priority_dropped += 1;
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "priority datagram queue full",
            ));
        }
        queue.high.push_back(bytes());
        drop(queue);
        writer.high_ready.notify_one();
        writer.wake.notify_one();
        Ok(())
    }

    #[cfg(test)]
    /// Admit all frames of one logical packet or none. They share one packet
    /// slot and one transport tag; each frame is charged its actual byte size.
    pub(crate) fn enqueue_normal<T: Any + Send + Sync>(&self, frames: Vec<Bytes>, tag: T) -> bool {
        let writer = &self.0.writer;
        let mut queue = writer.queue.lock().unwrap();
        if writer.is_closed() {
            return false;
        }
        let bytes = frames.iter().map(Bytes::len).sum();
        if frames.is_empty() || !queue.fits(bytes) {
            queue.stats.normal_dropped_queue_full += 1;
            return false;
        }
        queue.enqueue(frames, bytes, test_support::key(1), Box::new(tag));
        drop(queue);
        writer.wake.notify_one();
        true
    }

    /// Revoke matching traffic and revalidate the unaffected frames under the
    /// new generation, atomically with the sender's admission to QUIC.
    /// Only tags of type `T` can match; high-priority frames are untagged.
    /// Returns queued frames removed plus newly cancelled sends (excluding
    /// already-admitted frames recalled from the transport).
    pub(crate) fn revoke_where<T: Any>(&self, predicate: impl Fn(&T) -> bool) -> usize {
        let mut queue = self.0.writer.queue.lock().unwrap();
        let matches = |tag: &SendTag| tag.downcast_ref::<T>().is_some_and(&predicate);
        let mut removed = 0;
        let mut bytes = 0;
        let mut packets = 0;
        queue.normal.retain_mut(|flow| {
            let mut keep = |packet: &Packet| {
                if !matches(&packet.tag) {
                    return true;
                }
                removed += packet.frames.len();
                bytes += packet.charge;
                packets += 1;
                false
            };
            flow.tail.retain(&mut keep);
            if !keep(&flow.head) {
                let Some(next) = flow.tail.pop_front() else {
                    return false;
                };
                flow.head = next;
            }
            true
        });
        let mut ids = Vec::new();
        let mut cancelled = 0;
        if queue
            .in_flight
            .as_ref()
            .is_some_and(|packet| matches(&packet.tag))
        {
            let packet = queue.in_flight.take().unwrap();
            if packet.admitted != 0 {
                ids.push(packet.id);
            }
            bytes += packet.charge;
            packets += 1;
            removed += packet.frames.len();
            cancelled = usize::from(packet.polling);
            queue.stats.normal_cancelled_inflight += cancelled as u64;
            self.0.writer.high_ready.notify_one();
        }
        queue.stats.normal_purged_revoked += removed as u64;
        removed += cancelled;
        queue.stats.normal_queued_packets -= packets;
        queue.stats.normal_queued_bytes -= bytes;
        let mut retired = 0;
        queue.admitted.retain(|receipt| {
            if !matches(&receipt.tag) {
                return true;
            }
            retired += receipt.bytes;
            ids.push(receipt.id);
            false
        });
        queue.admitted_bytes -= retired;
        self.0.writer.purge(&ids);
        queue.normal_generation += 1;
        self.0.writer.credit.notify_waiters();
        removed
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) fn test_pressure_next_normal(&self, desktop: Vec<Vec<u8>>) {
        let sender = self.lease().sender(1).expect("live desktop sender");
        self.0.writer.queue.lock().unwrap().test_pressure = Some(TestPressure { sender, desktop });
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(crate) fn stats(&self) -> SchedulerStats {
        self.0.writer.queue.lock().unwrap().stats.clone()
    }
}

impl Writer {
    // Scheduler wire tags start at one. Use zero only for disposable pressure
    // traffic, never for a VN packet or an entry in the recall ledger.
    #[cfg(feature = "miocube-test-hooks")]
    fn test_fill_normal_transport(&self, size: usize) -> Option<TestPressure> {
        use futures_util::FutureExt;

        let pressure = self.queue.lock().unwrap().test_pressure.take()?;
        let filler = Bytes::from(vec![0; size]);
        for _ in 0..65_536 {
            match self
                .sink
                .send_normal(filler.clone(), 0, NonZeroUsize::MAX)
                .now_or_never()
            {
                Some(Ok(_)) => {}
                Some(Err(error)) => panic!("normal transport failed: {error}"),
                None => return Some(pressure),
            }
        }
        panic!("normal transport never backpressured");
    }

    fn is_closed(&self) -> bool {
        self.shutdown.is_cancelled() || self.sink.is_closed()
    }

    fn max_datagram_size(&self, _queue: &Queue) -> Option<usize> {
        let limit = self.sink.max_datagram_size()?;
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if let Some(cap) = _queue.test_budget {
            return Some(limit.min(cap));
        }
        Some(limit)
    }

    fn purge(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        self.sink.purge_normal(ids);
    }

    async fn run(&self) {
        let mut consecutive_high = 0;
        loop {
            tokio::task::consume_budget().await;
            if self.shutdown.is_cancelled() {
                return;
            }
            let (frame, draining) = {
                let mut queue = self.queue.lock().unwrap();
                if queue
                    .drain_sample
                    .is_none_or(|(at, _)| at.elapsed().as_millis() >= 5)
                    && let Some((head, drained)) = self.sink.normal_backlog()
                {
                    queue.sample(head, drained);
                    self.credit.notify_waiters();
                }
                let frame = queue.pop(&mut consecutive_high);
                // Immediate admission and pop share the revocation fence.
                let immediate = true;
                #[cfg(feature = "miocube-test-hooks")]
                let immediate = immediate && queue.test_pressure.is_none();
                let frame = match frame {
                    Some(ScheduledFrame::Normal(id, bytes, limit)) if immediate => {
                        let len = bytes.len();
                        match self.sink.try_send(bytes, Some((id, limit))) {
                            Ok((Some(bytes), recall)) => {
                                queue.retire(recall);
                                self.credit.notify_waiters();
                                Some(ScheduledFrame::Normal(id, bytes, limit))
                            }
                            result => {
                                let recall = result.as_ref().map_or(Recall::Unobserved, |r| r.1);
                                queue.settle(result.is_ok(), len, recall);
                                self.credit.notify_waiters();
                                continue;
                            }
                        }
                    }
                    frame => frame,
                };
                (
                    frame,
                    queue.drain_sample.is_some() && !queue.admitted.is_empty(),
                )
            };
            match frame {
                None if draining => {
                    // There is no packetization event when the last send did not
                    // block. Stop sampling as soon as the live ledger drains.
                    tokio::select! {
                        _ = self.wake.notified() => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                    }
                }
                None => self.wake.notified().await,
                Some(ScheduledFrame::High(bytes)) => {
                    let success = match self.sink.try_send(bytes, None) {
                        Ok((pending, recall)) => {
                            if let Recall::Oldest(_) = recall {
                                self.queue.lock().unwrap().retire(recall);
                                self.credit.notify_waiters();
                            }
                            match pending {
                                None => true,
                                Some(bytes) => self.sink.send_datagram_wait(bytes).await.is_ok(),
                            }
                        }
                        Err(_) => false,
                    };
                    let mut queue = self.queue.lock().unwrap();
                    queue.high_in_flight = false;
                    if success {
                        queue.stats.high_priority_sent += 1;
                    } else {
                        queue.stats.high_priority_dropped += 1;
                    }
                }
                Some(ScheduledFrame::Normal(id, bytes, limit)) => {
                    #[cfg(feature = "miocube-test-hooks")]
                    let mut pressure = self.test_fill_normal_transport(bytes.len());
                    let len = bytes.len();
                    let mut wait = self.sink.send_normal(bytes, id, limit);
                    loop {
                        tokio::select! {
                            biased;
                            _ = poll_fn(|cx| {
                                let mut queue = self.queue.lock().unwrap();
                                if self.shutdown.is_cancelled()
                                    || queue.in_flight.as_ref().is_none_or(|p| p.id != id)
                                {
                                    return Poll::Ready(());
                                }
                                // Revoke and each admission poll take this same fence.
                                match wait.as_mut().poll(cx) {
                                    Poll::Ready(result) => {
                                        queue.settle(result.is_ok(), len, result.unwrap_or(Recall::Unobserved));
                                    }
                                    Poll::Pending if !queue.high.is_empty() => {
                                        queue.settle(false, len, Recall::Unobserved);
                                        queue.stats.normal_dropped_for_priority += 1;
                                    }
                                    Poll::Pending => {
                                        #[cfg(feature = "miocube-test-hooks")]
                                        if let Some(test) = &mut pressure {
                                            drop(queue);
                                            for bytes in test.desktop.drain(..) {
                                                test.sender.send(&bytes).expect("enqueue desktop datagram");
                                            }
                                        }
                                        return Poll::Pending;
                                    }
                                }
                                self.credit.notify_waiters();
                                Poll::Ready(())
                            }) => break,
                            _ = self.high_ready.notified() => {}
                        }
                    }
                    #[cfg(feature = "miocube-test-hooks")]
                    if pressure.is_some() {
                        self.sink.purge_normal(&[0]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::time::Duration;
    use tokio::{sync::mpsc, time::timeout};

    pub(super) fn key(port: u16) -> SchedulingKey {
        use miocube_core::virtual_network::{acl_conntrack::FlowTuple, packet::VnProto};
        SchedulingKey::new(
            7,
            FlowTuple {
                local_ip: "::1".parse().unwrap(),
                local_port: Some(port),
                remote_ip: "::2".parse().unwrap(),
                remote_port: Some(53),
                proto: VnProto::Udp,
                icmp_id: None,
            },
        )
    }

    pub(crate) struct MockSink {
        pub(crate) recalled: Arc<Mutex<Vec<u64>>>,
        pub(crate) started: mpsc::UnboundedSender<(Bytes, tokio::sync::oneshot::Sender<()>)>,
    }

    impl DatagramSink for MockSink {
        fn max_datagram_size(&self) -> Option<usize> {
            Some(1500)
        }

        fn send_datagram_wait(
            &self,
            data: Bytes,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            Box::pin(async move {
                let (complete, wait) = tokio::sync::oneshot::channel();
                let immediately_ready = matches!(&data[..], b"VN 1" | b"VN 2");
                self.started.send((data, complete)).unwrap();
                if immediately_ready {
                    return Ok(());
                }
                wait.await.map_err(|error| error.to_string())
            })
        }
        fn send_normal(
            &self,
            data: Bytes,
            _: u64,
            _: NonZeroUsize,
        ) -> Pin<Box<dyn Future<Output = Result<Recall, String>> + Send + '_>> {
            Box::pin(async move {
                self.send_datagram_wait(data).await?;
                Ok(Recall::Unobserved)
            })
        }
        fn purge_normal(&self, tags: &[u64]) {
            self.recalled.lock().unwrap().extend_from_slice(tags);
        }
    }

    pub(crate) type Attempts = mpsc::UnboundedReceiver<(Bytes, tokio::sync::oneshot::Sender<()>)>;

    pub(crate) async fn next(attempts: &mut Attempts) -> (Bytes, tokio::sync::oneshot::Sender<()>) {
        timeout(Duration::from_secs(2), attempts.recv())
            .await
            .expect("datagram writer made no progress")
            .unwrap()
    }

    pub(crate) fn frame(bytes: &'static [u8]) -> Bytes {
        Bytes::from_static(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};
    use std::time::Duration;
    use tokio::{sync::mpsc, time::timeout};

    fn fixture() -> (DatagramScheduler, CancellationToken, Attempts) {
        let (started, attempts) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let writer = DatagramScheduler::spawn(
            MockSink {
                started,
                recalled: Default::default(),
            },
            cancel.clone(),
        );
        (writer, cancel, attempts)
    }

    #[tokio::test]
    async fn desktop_lease_and_sender_do_not_keep_the_writer_alive() {
        assert!(DatagramLease::default().sender(1).is_none());
        let (writer, _cancel, mut attempts) = fixture();
        let lease = writer.lease();
        let sender = lease.sender(2).unwrap();
        drop(writer);
        assert!(lease.sender(2).is_none());
        assert_eq!(
            sender.send(b"DI").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(
            timeout(Duration::from_secs(2), attempts.recv())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn desktop_sender_rechecks_size_and_rejects_queueing_during_shutdown() {
        let (writer, cancel, mut attempts) = fixture();
        let lease = writer.lease();
        let sender = lease.sender(24).unwrap();
        let _sent = writer.observe_test_send::<u64>(18);
        assert!(lease.sender(24).is_none());
        assert_eq!(
            sender.send(&[0; 24]).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        let pointer = lease.sender(18).unwrap();
        pointer.send(&[1; 18]).unwrap();
        let (bytes, mut pending) = next(&mut attempts).await;
        assert_eq!(&bytes[..], &[1; 18]);
        cancel.cancel();
        // Do not yield to the writer's cleanup task before these assertions.
        assert!(lease.sender(18).is_none());
        assert_eq!(
            pointer.send(b"DS").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(!writer.enqueue_normal(vec![frame(b"late")], 1u64));
        timeout(Duration::from_secs(2), pending.closed())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn drop_tail_keeps_oldest_and_drops_newest_on_packet_and_byte_bounds() {
        let (writer, cancel, mut attempts) = fixture();
        writer.enqueue_high_priority(frame(b"DI gate")).unwrap();
        let (_, gate) = next(&mut attempts).await;
        for _ in 0..MAX_HIGH_PRIORITY_QUEUE_PACKETS {
            writer.enqueue_high_priority(frame(b"DS old")).unwrap();
        }
        assert_eq!(
            writer
                .enqueue_high_priority(frame(b"DI new"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let old = 1u64;
        let new = 2u64;
        let count = MAX_NORMAL_QUEUE_PACKETS - 1;
        for _ in 0..count {
            assert!(writer.enqueue_normal(vec![frame(b"VN old"); 2], old));
        }
        assert_eq!(writer.stats().normal_queued_packets, count);
        assert!(writer.enqueue_normal(vec![frame(b"VN last")], old));
        assert!(!writer.enqueue_normal(vec![frame(b"VN new"); 2], new));
        assert_eq!(writer.revoke_where(|tag: &u64| *tag == old), 2 * count + 1);

        assert!(writer.enqueue_normal(vec![Bytes::from(vec![7; MAX_NORMAL_QUEUE_BYTES - 1])], old));
        assert!(!writer.enqueue_normal(vec![frame(b"a"), frame(b"b")], new));
        assert!(writer.enqueue_normal(vec![frame(b"c")], new));
        assert_eq!(writer.stats().normal_queued_bytes, MAX_NORMAL_QUEUE_BYTES);
        assert_eq!(writer.stats().normal_dropped_queue_full, 2);
        assert_eq!(writer.stats().high_priority_dropped, 1);
        gate.send(()).unwrap();
        for _ in 1..HIGH_PRIORITY_BURST_LIMIT {
            let (bytes, complete) = next(&mut attempts).await;
            assert_eq!(bytes, frame(b"DS old"));
            complete.send(()).unwrap();
        }
        let (bytes, _) = next(&mut attempts).await;
        assert_eq!(bytes.len(), MAX_NORMAL_QUEUE_BYTES - 1);
        assert!(bytes.iter().all(|byte| *byte == 7));
        cancel.cancel();
    }

    #[tokio::test]
    async fn high_priority_beats_normal_without_starving_it() {
        let (writer, cancel, mut attempts) = fixture();
        assert!(writer.enqueue_normal(vec![frame(b"VN 1"), frame(b"VN 2")], "office"));
        for _ in 0..HIGH_PRIORITY_BURST_LIMIT + 1 {
            writer.enqueue_high_priority(frame(b"DI")).unwrap();
        }
        for i in 0..HIGH_PRIORITY_BURST_LIMIT + 3 {
            let (bytes, complete) = next(&mut attempts).await;
            assert_eq!(
                bytes,
                if i == HIGH_PRIORITY_BURST_LIMIT {
                    frame(b"VN 1")
                } else if i == HIGH_PRIORITY_BURST_LIMIT + 2 {
                    frame(b"VN 2")
                } else {
                    frame(b"DI")
                }
            );
            if bytes == frame(b"DI") {
                complete.send(()).unwrap();
            }
        }
        cancel.cancel();
    }

    #[tokio::test]
    async fn desktop_preemption_discards_the_unsent_packet_suffix_and_settles_once() {
        for fragmented in [false, true] {
            let (writer, cancel, mut attempts) = fixture();
            let mut packet = vec![frame(b"VN stalled")];
            if fragmented {
                packet.push(frame(b"VN tail"));
            }
            assert!(writer.enqueue_normal(packet, "office"));
            let (bytes, stalled) = next(&mut attempts).await;
            assert_eq!(bytes, frame(b"VN stalled"));
            assert!(writer.enqueue_normal(vec![frame(b"VN next")], "office"));

            writer.enqueue_high_priority(frame(b"DI")).unwrap();
            writer.enqueue_high_priority(frame(b"DS")).unwrap();
            for expected in [b"DI", b"DS"] {
                let (bytes, complete) = next(&mut attempts).await;
                assert_eq!(bytes, frame(expected));
                assert!(stalled.is_closed());
                let stats = writer.stats();
                assert_eq!(stats.normal_dropped_for_priority, 1);
                assert_eq!(stats.normal_queued_packets, 1);
                assert_eq!(stats.normal_queued_bytes, b"VN next".len());
                complete.send(()).unwrap();
            }
            let (bytes, complete) = next(&mut attempts).await;
            assert_eq!(bytes, frame(b"VN next"));
            assert_eq!(writer.stats().normal_queued_packets, 1);
            complete.send(()).unwrap();
            // Fence the final admission before inspecting the empty queue.
            writer.enqueue_high_priority(frame(b"gate")).unwrap();
            assert_eq!(next(&mut attempts).await.0, frame(b"gate"));
            assert_eq!(
                writer.stats(),
                SchedulerStats {
                    high_priority_sent: 2,
                    normal_sent: 1,
                    normal_dropped_for_priority: 1,
                    ..SchedulerStats::default()
                }
            );
            cancel.cancel();
        }
    }

    #[tokio::test]
    async fn error_discards_tail_but_keeps_admitted_prefix_retractable() {
        let (writer, cancel, mut attempts) = fixture();
        assert!(writer.enqueue_normal(vec![frame(b"VN 1"), frame(b"fail"), frame(b"tail")], 1u64));
        assert!(writer.enqueue_normal(vec![frame(b"other")], 2u64));
        assert_eq!(next(&mut attempts).await.0, frame(b"VN 1"));
        let (bytes, failed) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"fail"));
        drop(failed);
        let (bytes, live) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"other"));
        let stats = writer.stats();
        assert_eq!(
            (stats.normal_queued_packets, stats.normal_queued_bytes),
            (1, 5)
        );
        assert_eq!(writer.0.writer.queue.lock().unwrap().admitted.len(), 1);
        assert_eq!(writer.revoke_where(|tag: &u64| *tag == 1), 0);
        assert!(writer.0.writer.queue.lock().unwrap().admitted.is_empty());
        live.send(()).unwrap();
        cancel.cancel();
    }

    #[tokio::test]
    async fn reservation_is_bounded_and_fenced_by_revocation() {
        let (writer, cancel, _) = fixture();
        let credit = writer.try_reserve_normal(MAX_NORMAL_QUEUE_BYTES).unwrap();
        assert_eq!(
            writer.try_reserve_normal(1).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.revoke_where(|_: &u64| true);
        assert_eq!(
            credit
                .submit(vec![frame(b"x")], key(1), 1u64)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(writer.reserve_normal(MAX_NORMAL_QUEUE_BYTES).await.unwrap());
        cancel.cancel();
    }

    struct ObservedSink {
        sent: mpsc::UnboundedSender<u64>,
        purged: Arc<Mutex<Vec<u64>>>,
        drain: bool,
    }

    impl DatagramSink for ObservedSink {
        fn max_datagram_size(&self) -> Option<usize> {
            Some(1500)
        }

        fn send_datagram_wait(
            &self,
            _: Bytes,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            unreachable!()
        }

        fn send_normal(
            &self,
            _: Bytes,
            tag: u64,
            _: NonZeroUsize,
        ) -> Pin<Box<dyn Future<Output = Result<Recall, String>> + Send + '_>> {
            Box::pin(async move {
                self.sent.send(tag).unwrap();
                // Admit 1,4,2,3. At 3 the prefix 1,4 has drained.
                Ok(Recall::Oldest(if self.drain {
                    None
                } else if tag == 3 {
                    Some(2)
                } else {
                    Some(1)
                }))
            })
        }

        fn purge_normal(&self, tags: &[u64]) {
            self.purged.lock().unwrap().extend_from_slice(tags);
        }
    }

    #[tokio::test]
    async fn direct_handoff_returns_packet_and_byte_credits() {
        let (sent, mut received) = mpsc::unbounded_channel();
        let writer = DatagramScheduler::spawn(
            ObservedSink {
                sent,
                purged: Default::default(),
                drain: true,
            },
            CancellationToken::new(),
        );
        for id in 1..=MAX_NORMAL_QUEUE_PACKETS + 1 {
            writer
                .try_reserve_normal(1)
                .unwrap()
                .submit(vec![frame(b"x")], key(1), id)
                .unwrap();
            assert_eq!(received.recv().await, Some(id as u64));
        }
        drop(writer.try_reserve_normal(MAX_NORMAL_QUEUE_BYTES).unwrap());
    }

    #[tokio::test]
    async fn sparse_flow_precedes_bulk_tail_and_recall_uses_admission_order() {
        for fragments in [1, 2] {
            let (sent, mut received) = mpsc::unbounded_channel();
            let purged = Arc::default();
            let writer = DatagramScheduler::spawn(
                ObservedSink {
                    sent,
                    purged: Arc::clone(&purged),
                    drain: false,
                },
                CancellationToken::new(),
            );
            for port in [1, 1, 1, 2] {
                writer
                    .try_reserve_normal(fragments)
                    .unwrap()
                    .submit(vec![frame(b"x"); fragments], key(port), port)
                    .unwrap();
            }
            for expected in [1, 4, 2, 3] {
                for _ in 0..fragments {
                    assert_eq!(received.recv().await, Some(expected));
                }
            }
            writer.revoke_where(|tag: &u16| *tag == 2);
            assert!(purged.lock().unwrap().is_empty());
            writer.revoke_where(|tag: &u16| *tag == 1);
            assert_eq!(*purged.lock().unwrap(), vec![2, 3]);
            drop(writer.try_reserve_normal(MAX_NORMAL_QUEUE_BYTES).unwrap());
        }
    }

    #[tokio::test]
    async fn revocation_removes_queued_and_inflight_frames_but_preserves_high_priority() {
        let (writer, cancel, mut attempts) = fixture();
        let (other, other_cancel, mut other_attempts) = fixture();
        let desktop = writer.lease().sender(2).unwrap();
        assert!(writer.enqueue_normal(vec![frame(b"VN pending"), frame(b"VN queued")], 1u64));
        let (bytes, mut revoked) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"VN pending"));
        assert!(writer.enqueue_normal(vec![frame(b"VN allowed")], 2u64));
        assert!(other.enqueue_normal(vec![frame(b"VN other")], 1u64));
        desktop.send(b"DS").unwrap();

        assert_eq!(writer.revoke_where(|tag: &u64| *tag < 2), 2);
        assert_eq!(writer.0.writer.queue.lock().unwrap().normal_generation, 1);
        assert_eq!(writer.revoke_where(|tag: &u64| *tag < 2), 0);
        assert_eq!(writer.stats().normal_purged_revoked, 1);
        assert_eq!(writer.stats().normal_cancelled_inflight, 1);
        timeout(Duration::from_secs(2), revoked.closed())
            .await
            .unwrap();
        let (bytes, high) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"DS"));
        let (bytes, other_live) = next(&mut other_attempts).await;
        assert_eq!(bytes, frame(b"VN other"));
        other_live.send(()).unwrap();
        other.lease().sender(2).unwrap().send(b"DI").unwrap();
        assert_eq!(next(&mut other_attempts).await.0, frame(b"DI"));
        assert_eq!(other.stats().normal_sent, 1);
        other_cancel.cancel();
        assert_eq!(writer.revoke_where(|tag: &u64| *tag == 3), 0);
        high.send(()).unwrap();
        let (bytes, live) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"VN allowed"));
        live.send(()).unwrap();
        desktop.send(b"DI").unwrap();
        let (bytes, _) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"DI"));
        assert_eq!(writer.stats().normal_sent, 1);
        assert_eq!(writer.stats().high_priority_sent, 1);
        cancel.cancel();
    }

    #[tokio::test]
    async fn connection_close_stops_its_writer_without_cancelling_the_owner() {
        let owner = CancellationToken::new();
        let closed = CancellationToken::new();
        let (started, mut attempts) = mpsc::unbounded_channel();
        let recalled = Arc::new(Mutex::new(Vec::new()));
        let writer = DatagramScheduler::spawn_inner(
            MockSink {
                started,
                recalled: recalled.clone(),
            },
            owner.clone(),
            closed.clone().cancelled_owned(),
        );
        assert!(writer.enqueue_normal(vec![frame(b"VN 1")], 1u64));
        assert_eq!(next(&mut attempts).await.0, frame(b"VN 1"));
        writer.enqueue_high_priority(frame(b"DI")).unwrap();
        let (_, mut pending) = next(&mut attempts).await;
        assert!(writer.enqueue_normal(vec![frame(b"queued")], 2u64));
        writer.enqueue_high_priority(frame(b"DS")).unwrap();

        closed.cancel();
        timeout(Duration::from_secs(2), pending.closed())
            .await
            .unwrap();
        assert!(!owner.is_cancelled());
        assert_eq!(*recalled.lock().unwrap(), vec![1]);
        let stats = writer.stats();
        assert_eq!(stats.high_priority_dropped, 2);
        assert_eq!(
            (stats.normal_queued_packets, stats.normal_queued_bytes),
            (0, 0)
        );
        assert!(!writer.enqueue_normal(vec![frame(b"late")], 3u64));
        assert_eq!(
            writer
                .enqueue_high_priority(frame(b"late"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}

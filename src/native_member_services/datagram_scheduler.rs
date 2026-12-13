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
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_NORMAL_QUEUE_PACKETS: usize = 128;
pub(crate) const MAX_NORMAL_QUEUE_BYTES: usize = 256 * 1024;
pub(crate) const MAX_HIGH_PRIORITY_QUEUE_PACKETS: usize = 64;
pub(crate) const HIGH_PRIORITY_BURST_LIMIT: usize = 8;

pub(crate) trait DatagramSink: Send + Sync + 'static {
    fn connection(&self) -> Option<&iroh::endpoint::Connection> {
        None
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn max_datagram_size(&self) -> Option<usize>;
    fn send_datagram_wait(
        &self,
        data: Bytes,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
    fn send_normal(
        &self,
        data: Bytes,
        tag: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
    fn purge_normal(&self, tag: u64);
}

impl DatagramSink for iroh::endpoint::Connection {
    fn connection(&self) -> Option<&iroh::endpoint::Connection> {
        Some(self)
    }

    fn is_closed(&self) -> bool {
        self.close_reason().is_some()
    }

    fn max_datagram_size(&self) -> Option<usize> {
        iroh::endpoint::Connection::max_datagram_size(self)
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
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            self.send_normal_datagram_wait(data, tag)
                .await
                .map_err(|err| err.to_string())
        })
    }
    fn purge_normal(&self, tag: u64) {
        self.purge_datagrams_by_tag(tag);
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

// Scheduling hints only. Authorization always uses the original typed tag.
// All fragments of a packet take the first fragment's flow and a single turn.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct FlowKey {
    binding: u64,
    addresses: [u8; 32],
    protocol: u8,
    ports: [u8; 4],
}

impl FlowKey {
    fn from_frame(frame: &[u8]) -> Self {
        use miocube_core::virtual_network::fragment::{
            FLAG_FRAGMENTED, FLAG_SINGLE, SINGLE_HEADER, VN_WIRE_VERSION,
        };
        let mut key = Self::default();
        if frame.len() < SINGLE_HEADER || !frame.starts_with(&[b'V', b'N', VN_WIRE_VERSION]) {
            return key;
        }
        key.binding = u64::from_be_bytes(frame[4..12].try_into().unwrap());
        let ip = match frame[3] {
            FLAG_SINGLE => &frame[SINGLE_HEADER..],
            FLAG_FRAGMENTED if frame.len() >= 18 => &frame[18..],
            _ => return key,
        };
        let offset = match ip.first().map(|b| b >> 4) {
            Some(4) if ip.len() >= 20 => {
                key.addresses[..8].copy_from_slice(&ip[12..20]);
                key.protocol = ip[9];
                usize::from(ip[0] & 15) * 4
            }
            Some(6) if ip.len() >= 40 => {
                key.addresses.copy_from_slice(&ip[8..40]);
                key.protocol = ip[6];
                40
            }
            _ => return key,
        };
        if matches!(key.protocol, 6 | 17) && ip.len() >= offset + 4 {
            key.ports.copy_from_slice(&ip[offset..offset + 4]);
        }
        key
    }
}

struct Packet {
    id: u64,
    frames: std::vec::IntoIter<Bytes>,
    tag: SendTag,
    charge: usize,
    admitted: usize,
    polling: bool,
}

struct Flow {
    key: FlowKey,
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

    fn enqueue(&mut self, frames: Vec<Bytes>, charge: usize, tag: SendTag) {
        let key = FlowKey::from_frame(&frames[0]);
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
    fn retire(&mut self, head: Option<u64>) {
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

    fn sample(&mut self, connection: &iroh::endpoint::Connection) {
        let now = Instant::now();
        let (head, _, _, drained) = connection.normal_datagram_backlog();
        self.retire(head);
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

    fn settle(&mut self, success: bool, bytes: usize, head: Option<Option<u64>>) {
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
        if let Some(head) = head {
            self.retire(head);
        }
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
        queue.enqueue(frames, bytes, Box::new(tag));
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
        queue.enqueue(frames, bytes, Box::new(tag));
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
            match self.sink.send_normal(filler.clone(), 0).now_or_never() {
                Some(Ok(())) => {}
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
        if let Some(connection) = self.sink.connection() {
            connection.purge_datagrams_by_tags(ids);
        } else {
            for id in ids {
                self.sink.purge_normal(*id);
            }
        }
    }

    async fn run(&self) {
        let mut consecutive_high = 0;
        let connection = self.sink.connection();
        loop {
            tokio::task::consume_budget().await;
            if self.shutdown.is_cancelled() {
                return;
            }
            let (frame, draining) = {
                let mut queue = self.queue.lock().unwrap();
                if let Some(connection) = connection
                    && queue
                        .drain_sample
                        .is_none_or(|(at, _)| at.elapsed().as_millis() >= 5)
                {
                    queue.sample(connection);
                    self.credit.notify_waiters();
                }
                let frame = queue.pop(&mut consecutive_high);
                // Admission and pop share the revocation fence. Only pressure
                // needs a second poll or a waiter registered with Noq.
                let immediate = connection;
                #[cfg(feature = "miocube-test-hooks")]
                let immediate = immediate.filter(|_| queue.test_pressure.is_none());
                let frame = match (frame, immediate) {
                    (Some(ScheduledFrame::Normal(id, bytes, limit)), Some(connection)) => {
                        let len = bytes.len();
                        match connection.try_send_datagram_non_evicting(bytes, Some((id, limit))) {
                            Ok((Some(bytes), head)) => {
                                queue.retire(head);
                                self.credit.notify_waiters();
                                Some(ScheduledFrame::Normal(id, bytes, limit))
                            }
                            result => {
                                queue.settle(
                                    result.is_ok(),
                                    len,
                                    result.ok().map(|(_, head)| head),
                                );
                                self.credit.notify_waiters();
                                continue;
                            }
                        }
                    }
                    (frame, _) => frame,
                };
                (frame, connection.is_some() && !queue.admitted.is_empty())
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
                    let success = if let Some(connection) = connection {
                        match connection.try_send_datagram_non_evicting(bytes, None) {
                            Ok((None, _)) => true,
                            Ok((Some(bytes), _)) => {
                                connection.send_datagram_wait(bytes).await.is_ok()
                            }
                            Err(_) => false,
                        }
                    } else {
                        self.sink.send_datagram_wait(bytes).await.is_ok()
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
                    let (concrete, mut other) = match connection {
                        Some(connection) => (
                            Some(connection.send_normal_datagram_wait_bounded(bytes, id, limit)),
                            None,
                        ),
                        None => (None, Some(self.sink.send_normal(bytes, id))),
                    };
                    tokio::pin!(concrete);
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
                                let result = if let Some(wait) = concrete.as_mut().as_pin_mut() {
                                    wait.poll_with_oldest(cx).map(|result| result.map(Some).map_err(|_| ()))
                                } else {
                                    other.as_mut().unwrap().as_mut().poll(cx)
                                        .map(|result| result.map(|_| None).map_err(|_| ()))
                                };
                                match result {
                                    Poll::Ready(result) => {
                                        queue.settle(result.is_ok(), len, result.ok().flatten());
                                    }
                                    Poll::Pending if !queue.high.is_empty() => {
                                        queue.settle(false, len, None);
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
                        self.sink.purge_normal(0);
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
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            self.send_datagram_wait(data)
        }
        fn purge_normal(&self, tag: u64) {
            self.recalled.lock().unwrap().push(tag);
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
            credit.submit(vec![frame(b"x")], 1u64).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(writer.reserve_normal(MAX_NORMAL_QUEUE_BYTES).await.unwrap());
        cancel.cancel();
    }

    #[test]
    fn sparse_flow_precedes_bulk_tail_and_recall_uses_admission_order() {
        let mut queue = Queue::default();
        for port in [1, 1, 1, 2] {
            let mut bytes = vec![0; 36];
            bytes[..4].copy_from_slice(b"VN\x02\x00");
            bytes[12] = 0x45;
            bytes[21] = 6;
            bytes[33] = port;
            queue.enqueue(vec![Bytes::from(bytes)], 36, Box::new(port));
        }
        for expected in [1, 4, 2, 3] {
            let Some(ScheduledFrame::Normal(id, _, _)) = queue.pop(&mut 0) else {
                panic!()
            };
            assert_eq!(id, expected);
            queue.settle(true, 36, Some(Some(1)));
        }
        queue.retire(Some(2));
        assert_eq!(queue.admitted.front().unwrap().id, 2);
        assert_eq!(queue.admitted_bytes, 72);
        queue.retire(None);
        assert!(queue.admitted.is_empty());
        assert_eq!(queue.admitted_bytes, 0);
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

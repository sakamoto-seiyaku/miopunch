//! Single pre-encryption DATAGRAM writer for a member connection.

use std::{
    any::Any,
    collections::VecDeque,
    future::{Future, poll_fn},
    io,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::Poll,
};

use bytes::Bytes;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_NORMAL_QUEUE_PACKETS: usize = 128;
pub(crate) const MAX_NORMAL_QUEUE_BYTES: usize = 256 * 1024;
pub(crate) const MAX_HIGH_PRIORITY_QUEUE_PACKETS: usize = 64;
pub(crate) const HIGH_PRIORITY_BURST_LIMIT: usize = 8;

pub(crate) trait DatagramSink: Send + Sync + 'static {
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

type SendTag = Arc<dyn Any + Send + Sync>;

struct NormalFrame {
    last: bool,
    wire_tag: u64,
    bytes: Bytes,
    tag: SendTag,
    generation: u64,
}

struct InFlight {
    last: bool,
    bytes: usize,
    tag: SendTag,
    generation: u64,
    cancel: CancellationToken,
}

enum ScheduledFrame {
    High(Bytes),
    Normal(NormalFrame, CancellationToken),
}

#[cfg(feature = "miocube-test-hooks")]
struct TestPressure {
    sender: ServiceDatagramSender,
    desktop: Vec<Vec<u8>>,
}

#[derive(Default)]
struct Queue {
    high: VecDeque<Bytes>,
    normal: VecDeque<NormalFrame>,
    high_in_flight: bool,
    in_flight: Option<InFlight>,
    stats: SchedulerStats,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    test_budget: Option<usize>,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    observed_sends: std::collections::HashMap<std::any::TypeId, u64>,
    #[cfg(feature = "miocube-test-hooks")]
    test_pressure: Option<TestPressure>,
    normal_generation: u64,
    next_tag: u64,
    admitted: VecDeque<(u64, SendTag)>,
}

impl Queue {
    fn pop(&mut self, consecutive_high: &mut usize) -> Option<ScheduledFrame> {
        if (self.normal.is_empty() || *consecutive_high < HIGH_PRIORITY_BURST_LIMIT)
            && let Some(bytes) = self.high.pop_front()
        {
            *consecutive_high = (*consecutive_high + 1).min(HIGH_PRIORITY_BURST_LIMIT);
            self.high_in_flight = true;
            return Some(ScheduledFrame::High(bytes));
        }
        let frame = self.normal.pop_front()?;
        *consecutive_high = 0;
        let cancel = CancellationToken::new();
        // Keep the packet and byte charges until admission or cancellation.
        self.in_flight = Some(InFlight {
            last: frame.last,
            bytes: frame.bytes.len(),
            tag: frame.tag.clone(),
            generation: frame.generation,
            cancel: cancel.clone(),
        });
        Some(ScheduledFrame::Normal(frame, cancel))
    }

    fn finish_normal(&mut self) -> Option<InFlight> {
        let flight = self.in_flight.take()?;
        self.stats.normal_queued_packets -= usize::from(flight.last);
        self.stats.normal_queued_bytes -= flight.bytes;
        Some(flight)
    }
}

struct Writer {
    sink: Box<dyn DatagramSink>,
    queue: Mutex<Queue>,
    wake: Notify,
    high_ready: Notify,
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
        DatagramScheduler(handle).enqueue_high_priority(Bytes::copy_from_slice(bytes))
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

impl DatagramScheduler {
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
            for (id, _) in queue.admitted.drain(..) {
                writer.sink.purge_normal(id);
            }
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
        let writer = &self.0.writer;
        let mut queue = writer.queue.lock().unwrap();
        if writer.is_closed() {
            queue.stats.high_priority_dropped += 1;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "datagram writer closed",
            ));
        }
        if writer
            .max_datagram_size(&queue)
            .is_none_or(|max| bytes.len() > max)
        {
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
        queue.high.push_back(bytes);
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
        if frames.is_empty() || queue.stats.normal_queued_packets >= MAX_NORMAL_QUEUE_PACKETS {
            queue.stats.normal_dropped_queue_full += 1;
            return false;
        }
        let available = MAX_NORMAL_QUEUE_BYTES - queue.stats.normal_queued_bytes;
        let bytes = frames.iter().try_fold(0usize, |total, frame| {
            (frame.len() <= available - total).then(|| total + frame.len())
        });
        let Some(bytes) = bytes else {
            queue.stats.normal_dropped_queue_full += 1;
            return false;
        };
        let tag: SendTag = Arc::new(tag);
        queue.stats.normal_queued_packets += 1;
        queue.next_tag = queue
            .next_tag
            .checked_add(1)
            .expect("datagram tag exhausted");
        let wire_tag = queue.next_tag;
        let count = frames.len();
        queue.stats.normal_queued_bytes += bytes;
        let generation = queue.normal_generation;
        for (i, bytes) in frames.into_iter().enumerate() {
            queue.normal.push_back(NormalFrame {
                last: i + 1 == count,
                wire_tag,
                bytes,
                tag: tag.clone(),
                generation,
            });
        }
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
        queue.normal.retain(|frame| {
            if matches(&frame.tag) {
                removed += 1;
                bytes += frame.bytes.len();
                packets += usize::from(frame.last);
                false
            } else {
                true
            }
        });
        queue.stats.normal_purged_revoked += removed as u64;
        queue.stats.normal_queued_packets -= packets;
        queue.stats.normal_queued_bytes -= bytes;
        if let Some(send) = &queue.in_flight
            && !send.cancel.is_cancelled()
            && matches(&send.tag)
        {
            send.cancel.cancel();
            queue.finish_normal();
            queue.stats.normal_cancelled_inflight += 1;
            removed += 1;
        }
        queue.admitted.retain(|(id, tag)| {
            if matches(tag) {
                self.0.writer.sink.purge_normal(*id);
                false
            } else {
                true
            }
        });
        queue.normal_generation += 1;
        let generation = queue.normal_generation;
        for frame in &mut queue.normal {
            frame.generation = generation;
        }
        if let Some(send) = &mut queue.in_flight
            && !send.cancel.is_cancelled()
        {
            send.generation = generation;
        }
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

    async fn run(&self) {
        let mut consecutive_high = 0;
        loop {
            // Yield under a continuously ready sink so shutdown/closed are
            // still polled even if producers keep refilling the queues.
            tokio::task::consume_budget().await;
            if self.shutdown.is_cancelled() {
                return;
            }
            let frame = self.queue.lock().unwrap().pop(&mut consecutive_high);
            match frame {
                None => self.wake.notified().await,
                Some(ScheduledFrame::High(bytes)) => {
                    let result = self.sink.send_datagram_wait(bytes).await;
                    let mut queue = self.queue.lock().unwrap();
                    queue.high_in_flight = false;
                    if result.is_ok() {
                        queue.stats.high_priority_sent += 1;
                    } else {
                        queue.stats.high_priority_dropped += 1;
                    }
                }
                Some(ScheduledFrame::Normal(frame, cancel)) => {
                    let wire_tag = frame.wire_tag;
                    #[cfg(feature = "miocube-test-hooks")]
                    let mut pressure = self.test_fill_normal_transport(frame.bytes.len());
                    let mut send = self.sink.send_normal(frame.bytes, wire_tag);
                    loop {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                self.queue.lock().unwrap().finish_normal();
                                break;
                            }
                            _ = poll_fn(|cx| {
                                // Authorization through admission is atomic with a purge.
                                // A Pending send never holds the lock between polls.
                                let mut queue = self.queue.lock().unwrap();
                                if cancel.is_cancelled()
                                    || !queue.in_flight.as_ref().is_some_and(|send| {
                                        send.generation == queue.normal_generation
                                    })
                                {
                                    queue.finish_normal();
                                    return Poll::Ready(());
                                }
                                match send.as_mut().poll(cx) {
                                    Poll::Ready(result) => {
                                        let flight = queue.finish_normal().expect("polled normal send");
                                        if result.is_ok() {
                                            #[cfg(any(test, feature = "miocube-test-hooks"))]
                                            if let Some(sent) = queue.observed_sends.get_mut(&flight.tag.as_ref().type_id()) {
                                                *sent += 1;
                                            }
                                            if queue.admitted.back().is_none_or(|(id,_)| *id != wire_tag) {
                                                // Bound the recall ledger. Retire a tag from QUIC before forgetting it.
                                                if queue.admitted.len() == 4096 {
                                                    let (old, _) = queue.admitted.pop_front().unwrap();
                                                    self.sink.purge_normal(old);
                                                }
                                                queue.admitted.push_back((wire_tag, flight.tag));
                                            }
                                            queue.stats.normal_sent += 1;
                                        }
                                        Poll::Ready(())
                                    }
                                    Poll::Pending if !queue.high.is_empty() => {
                                        // Drop this wait, never retry it. Only the last fragment
                                        // releases the shared packet slot.
                                        queue.finish_normal().expect("preempted normal send");
                                        queue.stats.normal_dropped_for_priority += 1;
                                        Poll::Ready(())
                                    }
                                    Poll::Pending => {
                                        #[cfg(feature = "miocube-test-hooks")]
                                        if let Some(test) = &mut pressure {
                                            drop(queue);
                                            for bytes in test.desktop.drain(..) {
                                                test.sender.send(&bytes).expect("enqueue desktop datagram");
                                            }
                                        }
                                        Poll::Pending
                                    }
                                }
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
    async fn desktop_preemption_drops_only_the_stalled_frame_and_settles_its_charge() {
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
                assert_eq!(stats.normal_queued_packets, 1 + usize::from(fragmented));
                let tail_bytes = if fragmented { b"VN tail".len() } else { 0 };
                assert_eq!(stats.normal_queued_bytes, tail_bytes + b"VN next".len());
                complete.send(()).unwrap();
            }
            if fragmented {
                let (bytes, complete) = next(&mut attempts).await;
                assert_eq!(bytes, frame(b"VN tail"));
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
                    normal_sent: 1 + u64::from(fragmented),
                    normal_dropped_for_priority: 1,
                    ..SchedulerStats::default()
                }
            );
            cancel.cancel();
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

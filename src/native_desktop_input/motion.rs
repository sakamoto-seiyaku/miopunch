use super::*;

pub(super) const DATAGRAM_BYTES: usize = 24;
use crate::native_member_services::DESKTOP_INPUT_DATAGRAM;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MotionDatagram {
    pub focus: u64,
    pub seq: u32,
    pub delta: Point,
}

impl MotionDatagram {
    #[cfg(any(windows, test))]
    pub fn encode(self) -> [u8; DATAGRAM_BYTES] {
        let mut bytes = [0; DATAGRAM_BYTES];
        self.write_into(&mut bytes);
        bytes
    }

    #[cfg(any(windows, test))]
    fn encode_owned(self) -> bytes::Bytes {
        let mut bytes = bytes::BytesMut::zeroed(DATAGRAM_BYTES);
        self.write_into(&mut bytes);
        bytes.freeze()
    }

    #[cfg(any(windows, test))]
    fn write_into(self, bytes: &mut [u8]) {
        bytes[..2].copy_from_slice(&DESKTOP_INPUT_DATAGRAM);
        bytes[2] = 1;
        bytes[4..12].copy_from_slice(&self.focus.to_be_bytes());
        bytes[12..16].copy_from_slice(&self.seq.to_be_bytes());
        bytes[16..20].copy_from_slice(&self.delta.x.to_be_bytes());
        bytes[20..24].copy_from_slice(&self.delta.y.to_be_bytes());
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != DATAGRAM_BYTES
            || bytes[..2] != DESKTOP_INPUT_DATAGRAM
            || bytes[2..4] != [1, 0]
        {
            return None;
        }
        Some(Self {
            focus: u64::from_be_bytes(bytes[4..12].try_into().unwrap()),
            seq: u32::from_be_bytes(bytes[12..16].try_into().unwrap()),
            delta: Point::new(
                i32::from_be_bytes(bytes[16..20].try_into().unwrap()),
                i32::from_be_bytes(bytes[20..24].try_into().unwrap()),
            ),
        })
    }

    fn epoch(self) -> u16 {
        (self.seq >> 16) as u16
    }
}

// The high bits of the monotonically increasing sequence identify the reliable
// input fence. Datagrams after a click must not run ahead of that click.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct MotionFence {
    next_epoch: u16,
    total: [i64; 2],
    pub stream_only: bool,
}

fn add(total: &mut [i64; 2], delta: Point) {
    total[0] += i64::from(delta.x);
    total[1] += i64::from(delta.y);
}

fn point([x, y]: [i64; 2]) -> Point {
    let clamp = |n: i64| n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Point::new(clamp(x), clamp(y))
}

#[cfg(any(windows, test))]
pub(super) struct MotionTx {
    pub datagrams: Option<super::ServiceDatagramSender>,
    epoch: u16,
    index: u16,
    sent: [i64; 2],
    pub(super) checkpoint_at: Option<tokio::time::Instant>,
    span_started: Option<tokio::time::Instant>,
    pub sequence: u64,
    pub perf: super::perf::Tx,
}

#[cfg(any(windows, test))]
impl MotionTx {
    pub fn new(datagrams: Option<super::ServiceDatagramSender>) -> Self {
        Self {
            datagrams,
            epoch: 0,
            index: 0,
            sent: [0; 2],
            checkpoint_at: None,
            span_started: None,
            sequence: 1,
            perf: Default::default(),
        }
    }

    pub fn send_datagram(&mut self, focus: u64, delta: Point) -> io::Result<bool> {
        let Some(sender) = &self.datagrams else {
            return Ok(false);
        };
        let Some(index) = self.index.checked_add(1) else {
            // Open a new epoch on the reliable fallback, without sequence wrap.
            return Ok(false);
        };
        let seq = (u32::from(self.epoch) << 16) | u32::from(index);
        if let Err(error) = sender.send_owned(MotionDatagram { focus, seq, delta }.encode_owned()) {
            self.datagrams = None;
            return Err(error);
        }
        self.record(index, delta, tokio::time::Instant::now());
        Ok(true)
    }

    fn record(&mut self, index: u16, delta: Point, now: tokio::time::Instant) {
        self.index = index;
        add(&mut self.sent, delta);
        let start = *self.span_started.get_or_insert(now);
        self.checkpoint_at =
            Some((now + Duration::from_millis(32)).min(start + Duration::from_millis(120)));
    }

    pub fn fence(&mut self, delta: Point) -> Option<MotionFence> {
        if self.datagrams.is_none() && self.index == 0 {
            return None;
        }
        let mut total = self.sent;
        add(&mut total, delta);
        self.advance();
        Some(MotionFence {
            next_epoch: self.epoch,
            total,
            stream_only: self.datagrams.is_none(),
        })
    }

    pub fn resume(&mut self) -> Option<u16> {
        // Keep advertising the latest watermark even after a fallback; a
        // stale reliable fence may have been rejected while the link paused.
        if self.datagrams.is_none() && self.epoch == 0 {
            return None;
        }
        self.advance();
        Some(self.epoch)
    }

    pub fn transport(&self) -> &'static str {
        if self.datagrams.is_some() {
            "datagram"
        } else {
            "stream"
        }
    }

    pub fn tick(&mut self) {
        self.perf.tick(self.transport());
    }

    pub async fn write(
        &mut self,
        send: &mut DataWriter,
        event: &Event,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        let start = Instant::now();
        let result = super::write(send, event, cancel).await;
        self.perf.write_wait(start);
        result
    }

    pub async fn send_motion(
        &mut self,
        send: &mut DataWriter,
        session: (u64, u64),
        delta: Point,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        if delta == Point::default() {
            return Ok(());
        }
        match self.send_datagram(session.0, delta) {
            Ok(true) => {
                self.perf.packet();
                return Ok(());
            }
            Ok(false) => {}
            Err(_) => self.perf.datagram_err_count += 1,
        }
        let fence = self.fence(delta);
        let input = Input::Motion(if fence.is_some() {
            Point::default()
        } else {
            delta
        });
        self.ordered(send, session, input, fence, cancel).await
    }

    // Yield and Leave have no fence field of their own. Reconcile any
    // datagrams already sent before writing those controls to the stream.
    pub async fn flush_fence(
        &mut self,
        send: &mut DataWriter,
        session: (u64, u64),
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        if self.index == 0 {
            return Ok(());
        }
        let fence = self.fence(Point::default());
        self.ordered(
            send,
            session,
            Input::Motion(Point::default()),
            fence,
            cancel,
        )
        .await
    }

    pub async fn discrete(
        &mut self,
        send: &mut DataWriter,
        session: (u64, u64),
        input: Input,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        if self.index != 0 && matches!(input, Input::Button { .. } | Input::Wheel { .. }) {
            self.perf.flush_for_click += 1;
        }
        let fence = self.fence(Point::default());
        self.ordered(send, session, input, fence, cancel).await
    }

    async fn ordered(
        &mut self,
        send: &mut DataWriter,
        (focus, grant): (u64, u64),
        input: Input,
        motion_fence: Option<MotionFence>,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        self.write(
            send,
            &Event::Ordered {
                focus,
                grant,
                sequence: self.sequence,
                input,
                motion_fence,
            },
            cancel,
        )
        .await?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("desktop input sequence exhausted")?;
        if matches!(input, Input::Motion(_))
            || motion_fence.is_some_and(|fence| fence.total != [0; 2])
        {
            self.perf.packet();
        }
        Ok(())
    }

    fn advance(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.index = 0;
        self.span_started = None;
        self.checkpoint_at = None;
        self.sent = [0; 2];
        if self.epoch == u16::MAX {
            self.datagrams = None;
        }
    }
}

#[cfg(any(windows, test))]
impl Drop for MotionTx {
    fn drop(&mut self) {
        self.perf.log(self.transport());
    }
}

pub(super) type DatagramInbox = tokio::sync::broadcast::Receiver<bytes::Bytes>;

pub(super) struct MotionRx {
    inbox: DatagramInbox,
    epoch: u16,
    last_motion_seq: u32,
    accepted: [i64; 2],
    future: std::collections::VecDeque<MotionDatagram>,
    future_ready: bool,
}

impl MotionRx {
    pub fn new(inbox: DatagramInbox) -> Self {
        Self {
            inbox,
            epoch: 0,
            last_motion_seq: 0,
            accepted: [0; 2],
            future: Default::default(),
            future_ready: false,
        }
    }

    pub fn reconcile(&mut self, fence: MotionFence) -> Result<Point, ClientError> {
        if self.epoch.checked_add(1) != Some(fence.next_epoch) {
            return Err("invalid desktop motion fence".into());
        }
        let difference = std::array::from_fn(|i| fence.total[i].saturating_sub(self.accepted[i]));
        self.advance(fence.next_epoch);
        Ok(point(difference))
    }

    pub fn resume(&mut self, epoch: u16) {
        if epoch > self.epoch {
            self.advance(epoch);
        }
    }

    fn advance(&mut self, epoch: u16) {
        self.epoch = epoch;
        self.last_motion_seq = u32::from(self.epoch) << 16;
        self.accepted = [0; 2];
        self.future_ready = !self.future.is_empty();
    }

    pub async fn receive(&mut self, focus: u64, perf: &mut super::perf::Rx) -> Option<Point> {
        use tokio::sync::broadcast::error::{RecvError, TryRecvError};
        let mut total = [0; 2];
        let mut count = 0;
        // A reliable fence can unblock motion already read off the datagram
        // queue. Future packets stay queued in arrival order, bounded to 64.
        if self.future_ready {
            self.future_ready = false;
            for _ in 0..self.future.len() {
                let packet = self.future.pop_front().unwrap();
                self.collect(packet, &mut total, &mut count, perf);
            }
        }
        let mut budget = 64;
        if count == 0 {
            match self.inbox.recv().await {
                Ok(bytes) => {
                    self.ingest(&bytes, focus, &mut total, &mut count, perf);
                    budget -= 1;
                }
                Err(RecvError::Lagged(n)) => perf.dropped_stale_dgrams += n,
                Err(RecvError::Closed) => return None,
            }
        }
        for _ in 0..budget {
            match self.inbox.try_recv() {
                Ok(bytes) => self.ingest(&bytes, focus, &mut total, &mut count, perf),
                Err(TryRecvError::Lagged(n)) => perf.dropped_stale_dgrams += n,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if count > 1 {
            perf.drained_batches += 1;
        }
        Some(point(total))
    }

    fn ingest(
        &mut self,
        bytes: &[u8],
        focus: u64,
        total: &mut [i64; 2],
        count: &mut u64,
        perf: &mut super::perf::Rx,
    ) {
        if let Some(packet) = MotionDatagram::decode(bytes).filter(|packet| packet.focus == focus) {
            perf.datagram_arrived();
            self.collect(packet, total, count, perf);
        }
    }

    fn collect(
        &mut self,
        packet: MotionDatagram,
        total: &mut [i64; 2],
        count: &mut u64,
        perf: &mut super::perf::Rx,
    ) {
        if packet.seq <= self.last_motion_seq
            || packet.seq as u16 == 0
            || packet.epoch() == u16::MAX
        {
            perf.dropped_stale_dgrams += 1;
        } else if packet.epoch() > self.epoch {
            if self.future.len() == 64 {
                self.future.pop_front();
                perf.dropped_stale_dgrams += 1;
            }
            self.future.push_back(packet);
        } else {
            self.last_motion_seq = packet.seq;
            add(&mut self.accepted, packet.delta);
            add(total, packet.delta);
            *count += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datagram_wire_format_is_fixed_and_versioned() {
        let packet = MotionDatagram {
            focus: 0x0102_0304_0506_0708,
            seq: 0x1020_3040,
            delta: Point::new(-20, 72),
        };
        let expected = *b"DI\x01\x00\x01\x02\x03\x04\x05\x06\x07\x08\x10\x20\x30\x40\xff\xff\xff\xec\x00\x00\x00\x48";
        assert_eq!(packet.encode(), expected);
        assert_eq!(packet.encode_owned().as_ref(), &expected);
        assert_eq!(MotionDatagram::decode(&expected), Some(packet));
        assert_eq!(MotionDatagram::decode(&expected[..23]), None);
        for offset in [0, 1, 2, 3] {
            let mut invalid = expected;
            invalid[offset] ^= 0x80;
            assert_eq!(MotionDatagram::decode(&invalid), None);
        }
    }

    #[tokio::test]
    async fn receive_drains_matching_motion_and_recovers_loss_at_the_click_fence()
    -> Result<(), ClientError> {
        let (send, inbox) = tokio::sync::broadcast::channel(16);
        let mut rx = MotionRx::new(inbox);
        let mut perf = super::super::perf::Rx::new(true);
        let enqueue = |focus, seq, delta| {
            send.send(MotionDatagram { focus, seq, delta }.encode_owned())
                .unwrap();
        };
        enqueue(2, 9, Point::new(99, 99)); // another focus
        enqueue(1, 2, Point::new(5, 6));
        enqueue(1, 1, Point::new(2, 3)); // out of order
        enqueue(1, 2, Point::new(99, 99)); // duplicate
        enqueue(1, 3, Point::new(1, -5));
        enqueue(1, 0x1_0001, Point::new(12, 4)); // after the click
        assert_eq!(rx.receive(1, &mut perf).await, Some(Point::new(6, 1)));
        assert_eq!(perf.recv_dgrams, 5);
        assert_eq!(perf.dropped_stale_dgrams, 2);
        assert_eq!(perf.drained_batches, 1);
        assert_eq!(
            rx.reconcile(MotionFence {
                next_epoch: 1,
                total: [12, 9], // includes the lost packet and pending motion
                stream_only: false,
            })?,
            Point::new(6, 8)
        );
        enqueue(1, 4, Point::new(99, 99)); // old epoch arrived after the click
        assert_eq!(rx.receive(1, &mut perf).await, Some(Point::new(12, 4)));
        assert_eq!(perf.dropped_stale_dgrams, 3);
        Ok(())
    }

    #[tokio::test]
    async fn quiet_checkpoint_repairs_reordering_before_click() -> Result<(), ClientError> {
        let (send, inbox) = tokio::sync::broadcast::channel(8);
        let mut rx = MotionRx::new(inbox);
        let mut tx = MotionTx::new(None);
        let mut perf = super::super::perf::Rx::new(true);
        assert!(tx.checkpoint_at.is_none());
        let start = tokio::time::Instant::now();
        for (index, dx) in [(1, 20), (2, 5), (3, 1)] {
            tx.record(index, Point::new(dx, 0), start);
        }
        let enqueue = |seq, dx| {
            send.send(
                MotionDatagram {
                    focus: 1,
                    seq,
                    delta: Point::new(dx, 0),
                }
                .encode_owned(),
            )
            .unwrap();
        };
        enqueue(2, 5);
        enqueue(1, 20);
        enqueue(3, 1);
        assert_eq!(rx.receive(1, &mut perf).await, Some(Point::new(6, 0)));
        assert_eq!(tx.checkpoint_at, Some(start + Duration::from_millis(32)));
        tokio::time::sleep_until(tx.checkpoint_at.unwrap()).await;
        let checkpoint = tx.fence(Point::default()).unwrap();
        assert_eq!(rx.reconcile(checkpoint)?, Point::new(20, 0));
        assert!(tx.checkpoint_at.is_none());
        enqueue(1, 20);
        assert_eq!(rx.receive(1, &mut perf).await, Some(Point::default()));
        assert_eq!(
            rx.reconcile(MotionFence {
                next_epoch: 2,
                total: [0; 2],
                stream_only: false,
            })?,
            Point::default()
        );
        tx.record(1, Point::new(1, 0), start);
        tx.record(2, Point::new(1, 0), start + Duration::from_millis(105));
        assert_eq!(tx.checkpoint_at, Some(start + Duration::from_millis(120)));
        Ok(())
    }

    #[tokio::test]
    async fn fallback_motion_writes_without_waiting_for_more_input() -> Result<(), ClientError> {
        use tokio::io::AsyncReadExt;

        let (stream, mut read, _) = DataStream::local(4096);
        let (mut send, _) = stream.split();
        let mut tx = MotionTx::new(None);
        let cancel = CancellationToken::new();
        let button = Input::Button {
            button: crate::desktop_input::Button::Left,
            down: true,
        };
        let delta = Point::new(4, -2);
        // A ready writer must be enough to send even a single motion event.
        futures_util::FutureExt::now_or_never(tx.send_motion(&mut send, (1, 0), delta, &cancel))
            .expect("ready writer, no timer or subsequent event required")?;
        assert_eq!(tx.perf.sent_packets, 1);
        tx.discrete(&mut send, (1, 0), button, &cancel).await?;
        for (index, expected) in [Input::Motion(delta), button].into_iter().enumerate() {
            let mut payload = vec![0; read.read_u32().await? as usize];
            read.read_exact(&mut payload).await?;
            assert!(matches!(
                serde_json::from_slice::<Event>(&payload)?,
                Event::Ordered { motion_fence: None, sequence, input, .. }
                    if sequence == index as u64 + 1 && input == expected
            ));
        }
        assert_eq!(tx.perf.flush_for_click, 0);
        Ok(())
    }
}

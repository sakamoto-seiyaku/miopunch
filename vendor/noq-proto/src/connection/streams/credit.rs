//! Effective flow windows for opted-in admitted member carrier streams.
use crate::{StreamId, TransportError, VarInt, frame::MemberCredit};

use super::{Retransmits, StreamEvent, StreamsState};

/// Receive offsets for one opted-in stream, including its non-business prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemberReceiveCredit {
    /// Largest byte position requested by the sending half.
    pub requested: u64,
    /// Largest byte position committed by the receiving half.
    pub granted: u64,
    /// Largest byte position already received, including gaps.
    pub arrived: u64,
    /// Whether unused credit is currently being recalled.
    pub recalling: bool,
}

impl MemberReceiveCredit {
    /// Bytes still charged to a stopped receiver. Only the application's
    /// accepted contiguous prefix or a settled lower grant can reduce this
    /// count: the receive high-water mark can cover holes still in flight.
    pub fn unaccepted_at_retirement(self, accepted: u64) -> u64 {
        self.granted - accepted
    }
}

/// Aggregate offsets and actual received credit frames for terminal carriers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemberTerminalCredit {
    /// Valid credit request on the current (or next, while recalling) epoch.
    pub requested: u64,
    /// Maximum cumulative payload the peer is permitted to submit.
    pub granted: u64,
    /// Cumulative high-water growth of all terminal payload streams, including holes.
    pub arrived: u64,
    /// Payload discarded rather than transferred to a retained channel.
    pub discarded: u64,
    /// Whether the peer is still allowed to use the previous allowance.
    pub recalling: bool,
    /// Number of recalled receive epochs successfully fenced by peer SETTLED.
    pub settled_epochs: u64,
    /// Terminal NEED frames observed on this transport.
    pub need_frames: u64,
    /// Terminal GRANT frames observed on this transport.
    pub grant_frames: u64,
}

// Class operations are distinguished by operation, not a stream identity.
pub(super) const TERMINAL_CLASS_ID: StreamId = StreamId(0);

#[derive(Debug, Default)]
pub(super) struct TerminalCredit {
    pub(super) receive: MemberTerminalCredit,
    next_request: u64,
    send_limit: u64,
    send_epoch: u64,
    send_request: u64,
    send_recalled: Option<(u64, u64)>,
    pub(super) sent: u64,
    blocked_writes: std::collections::BTreeMap<StreamId, u64>,
}

impl TerminalCredit {
    pub(super) fn write_limit(&mut self, pending: &mut Retransmits, id: StreamId, wanted: u64) -> u64 {
        let remaining = self.send_limit - self.sent;
        if remaining == 0 && wanted > 0 {
            self.blocked_writes.insert(id, wanted);
            let target = self
                .sent
                .saturating_add(wanted)
                .min(VarInt::MAX.into_inner());
            if target > self.send_request {
                self.send_request = target;
                queue(
                    pending,
                    TERMINAL_CLASS_ID,
                    MemberCredit::TERMINAL_NEED,
                    self.send_epoch,
                    target,
                );
            }
        }
        remaining
    }

    pub(super) fn submitted(&mut self, id: StreamId, count: u64) {
        self.sent += count;
        if let Some(wanted) = self.blocked_writes.get_mut(&id) {
            *wanted = wanted.saturating_sub(count);
            if *wanted == 0 { self.blocked_writes.remove(&id); }
        }
    }

    pub(super) fn cancel_write(&mut self, id: StreamId, pending: &mut Retransmits) {
        if self.blocked_writes.remove(&id).is_some() {
            let live = self.blocked_writes.values().copied().max().unwrap_or(0);
            if self.sent.saturating_add(live) < self.send_request {
                // The old NEED can already be in flight. Settle that epoch;
                // surviving writers will request only their remaining bytes.
                queue(pending, TERMINAL_CLASS_ID, MemberCredit::TERMINAL_WITHDRAW, self.send_epoch, self.sent);
            }
        }
    }

    pub(super) fn grant(&mut self, pending: &mut Retransmits, offset: u64) {
        if !self.receive.recalling && offset > self.receive.granted {
            let offset = offset.min(VarInt::MAX.into_inner());
            self.receive.granted = offset;
            queue(
                pending,
                TERMINAL_CLASS_ID,
                MemberCredit::TERMINAL_GRANT,
                self.receive.settled_epochs,
                offset,
            );
        }
    }

    pub(super) fn recall(&mut self, pending: &mut Retransmits) {
        if !self.receive.recalling {
            self.receive.recalling = true;
            queue(
                pending,
                TERMINAL_CLASS_ID,
                MemberCredit::TERMINAL_RECALL,
                self.receive.settled_epochs,
                0,
            );
        }
    }

    fn received(
        &mut self,
        frame: MemberCredit,
        pending: &mut Retransmits,
    ) -> Result<bool, TransportError> {
        let epoch = frame.epoch.into_inner();
        let offset = frame.offset.into_inner();
        let wake_writers = match frame.operation.into_inner() {
            MemberCredit::TERMINAL_NEED => {
                self.receive.need_frames += 1;
                if epoch == self.receive.settled_epochs {
                    self.receive.requested = self.receive.requested.max(offset);
                } else if self.receive.recalling && epoch == self.receive.settled_epochs + 1 {
                    self.next_request = self.next_request.max(offset);
                }
                false
            }
            MemberCredit::TERMINAL_GRANT => {
                self.receive.grant_frames += 1;
                if epoch == self.send_epoch && offset > self.send_limit {
                    self.send_limit = offset;
                    true
                } else {
                    false
                }
            }
            MemberCredit::TERMINAL_WITHDRAW => {
                if epoch == self.receive.settled_epochs { self.recall(pending); }
                false
            }
            MemberCredit::TERMINAL_RECALL => {
                if let Some((previous, settled)) = self.send_recalled
                    && epoch == previous
                {
                    queue(
                        pending,
                        TERMINAL_CLASS_ID,
                        MemberCredit::TERMINAL_SETTLED,
                        epoch,
                        settled,
                    );
                    false
                } else if epoch == self.send_epoch {
                    self.send_limit = self.sent;
                    self.send_epoch += 1;
                    self.send_request = self.sent;
                    self.blocked_writes.clear();
                    self.send_recalled = Some((epoch, self.sent));
                    queue(
                        pending,
                        TERMINAL_CLASS_ID,
                        MemberCredit::TERMINAL_SETTLED,
                        epoch,
                        self.sent,
                    );
                    true
                } else {
                    false
                }
            }
            MemberCredit::TERMINAL_SETTLED => {
                if self.receive.recalling && epoch == self.receive.settled_epochs {
                    if offset < self.receive.arrived || offset > self.receive.granted {
                        return Err(TransportError::FLOW_CONTROL_ERROR(
                            "invalid retired terminal credit",
                        ));
                    }
                    self.receive.granted = offset;
                    self.receive.settled_epochs += 1;
                    self.receive.recalling = false;
                    self.receive.requested = std::mem::take(&mut self.next_request);
                }
                false
            }
            _ => {
                return Err(TransportError::FRAME_ENCODING_ERROR(
                    "invalid terminal credit operation",
                ));
            }
        };
        Ok(wake_writers)
    }
}

#[derive(Debug)]
pub(super) struct Credit {
    pub(super) terminal: bool,
    pub(super) send_prefix: u64,
    pub(super) receive_prefix: u64,
    send_limit: u64,
    send_epoch: u64,
    send_request: u64,
    send_recalled: Option<(u64, u64)>,
    receive_limit: u64,
    receive_epoch: u64,
    receive_request: u64,
    next_request: u64,
    receive_recalling: bool,
}

impl Credit {
    pub(super) fn new(send_prefix: u64, receive_prefix: u64, terminal: bool) -> Self {
        Self {
            terminal,
            send_prefix,
            receive_prefix,
            send_limit: send_prefix,
            send_epoch: 0,
            send_request: 0,
            send_recalled: None,
            receive_limit: receive_prefix,
            receive_epoch: 0,
            receive_request: 0,
            next_request: 0,
            receive_recalling: false,
        }
    }

    pub(super) fn receive_limit(&self) -> u64 {
        self.receive_limit
    }

    pub(super) fn terminal_send_limit(&self, offset: u64) -> u64 {
        self.send_limit.saturating_sub(offset)
    }

    pub(super) fn send_limit(
        &mut self,
        pending: &mut Retransmits,
        id: StreamId,
        offset: u64,
        wanted: u64,
    ) -> u64 {
        let target = offset.saturating_add(wanted).min(VarInt::MAX.into_inner());
        if self.send_limit < target && self.send_request < target {
            self.send_request = target;
            queue(pending, id, MemberCredit::NEED, self.send_epoch, target);
        }
        self.send_limit.saturating_sub(offset)
    }

    pub(super) fn receive_status(&self, arrived: u64) -> MemberReceiveCredit {
        MemberReceiveCredit {
            requested: self.receive_request,
            granted: self.receive_limit,
            arrived,
            recalling: self.receive_recalling,
        }
    }

    pub(super) fn grant(&mut self, pending: &mut Retransmits, id: StreamId, offset: u64) {
        let offset = offset.min(VarInt::MAX.into_inner());
        if self.receive_recalling || offset <= self.receive_limit {
            return;
        }
        self.receive_limit = offset;
        queue(pending, id, MemberCredit::GRANT, self.receive_epoch, offset);
    }

    pub(super) fn recall(&mut self, pending: &mut Retransmits, id: StreamId) {
        if !self.receive_recalling {
            self.receive_recalling = true;
            queue(pending, id, MemberCredit::RECALL, self.receive_epoch, 0);
        }
    }
}

pub(super) fn queue(
    pending: &mut Retransmits,
    id: StreamId,
    operation: u64,
    epoch: u64,
    offset: u64,
) {
    // At most the newest locally generated entry of each type per stream.
    pending
        .member_credit
        .retain(|entry| entry.id != id || entry.operation.into_inner() != operation);
    pending.member_credit.insert(MemberCredit {
        id,
        operation: VarInt::try_from(operation).expect("credit operation"),
        epoch: VarInt::try_from(epoch).expect("credit epoch"),
        offset: VarInt::try_from(offset).expect("credit stream offset"),
    });
}

impl StreamsState {
    pub(crate) fn received_member_credit(
        &mut self,
        frame: MemberCredit,
        pending: &mut Retransmits,
    ) -> Result<(), TransportError> {
        if !self.bi_control_reserve || frame.id.dir() != crate::Dir::Bi {
            return Err(TransportError::PROTOCOL_VIOLATION(
                "unexpected member credit frame",
            ));
        }
        let operation = frame.operation.into_inner();
        if (MemberCredit::TERMINAL_NEED..=MemberCredit::TERMINAL_WITHDRAW).contains(&operation) {
            if frame.id != TERMINAL_CLASS_ID {
                return Err(TransportError::PROTOCOL_VIOLATION(
                    "invalid terminal class credit scope",
                ));
            }
            let wake_writers = self.terminal_credit.received(frame, pending)?;
            self.member_terminal_credit_changed();
            if wake_writers {
                self.events
                    .extend(self.credit.iter().filter_map(|(&id, credit)| {
                        credit.terminal.then_some(StreamEvent::Writable { id })
                    }));
            }
            return Ok(());
        }
        if operation == MemberCredit::CONTROL_CONSUMED {
            let consumed = frame.offset.into_inner();
            if consumed > self.control_sent {
                return Err(TransportError::FLOW_CONTROL_ERROR(
                    "invalid member control credit",
                ));
            }
            self.peer_control_consumed = self.peer_control_consumed.max(consumed);
            return Ok(());
        }
        let Some(credit) = self.credit.get_mut(&frame.id) else {
            // A packet from a retired carrier can arrive after either half closed.
            return Ok(());
        };
        let id = frame.id;
        let epoch = frame.epoch.into_inner();
        let offset = frame.offset.into_inner();
        match operation {
            MemberCredit::NEED => {
                if epoch == credit.receive_epoch && offset > credit.receive_request {
                    credit.receive_request = offset;
                    self.events.push_back(StreamEvent::Readable { id });
                } else if credit.receive_recalling && epoch == credit.receive_epoch + 1 {
                    credit.next_request = credit.next_request.max(offset);
                }
            }
            MemberCredit::GRANT => {
                if epoch == credit.send_epoch && offset > credit.send_limit {
                    credit.send_limit = offset;
                    self.events.push_back(StreamEvent::Writable { id });
                }
            }
            MemberCredit::RECALL => {
                if let Some((previous, settled)) = credit.send_recalled
                    && epoch == previous
                {
                    queue(pending, id, MemberCredit::SETTLED, epoch, settled);
                } else if epoch == credit.send_epoch {
                    let Some(send) = self.send.get(&id) else {
                        return Ok(());
                    };
                    let spent = send.as_ref().map_or(0, |stream| stream.offset());
                    credit.send_limit = spent;
                    credit.send_epoch += 1;
                    credit.send_request = spent;
                    credit.send_recalled = Some((epoch, spent));
                    self.events.push_back(StreamEvent::Writable { id });
                    queue(pending, id, MemberCredit::SETTLED, epoch, spent);
                }
            }
            MemberCredit::SETTLED => {
                if credit.receive_recalling && epoch == credit.receive_epoch {
                    let arrived = self
                        .recv
                        .get(&id)
                        .and_then(Option::as_ref)
                        .and_then(|stream| stream.as_open_recv())
                        .map_or(0, |stream| stream.end);
                    if offset < arrived || offset > credit.receive_limit {
                        return Err(TransportError::FLOW_CONTROL_ERROR(
                            "invalid retired member credit",
                        ));
                    }
                    credit.receive_limit = offset;
                    credit.receive_epoch += 1;
                    credit.receive_request = std::mem::take(&mut credit.next_request);
                    credit.receive_recalling = false;
                    self.events.push_back(StreamEvent::Readable { id });
                }
            }
            _ => {
                return Err(TransportError::FRAME_ENCODING_ERROR(
                    "invalid member credit operation",
                ));
            }
        }
        Ok(())
    }
}

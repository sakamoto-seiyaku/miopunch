//! Node reservations for the shared terminal receive window of each member QUIC.
use std::collections::BTreeMap;

use iroh::endpoint::{MemberTerminalCredit, StreamControl};

use super::{CHUNK_BYTES, ChannelBudget, ChannelClass, State, TERMINAL_RESERVE_BYTES, Usage};

#[derive(Default)]
pub(super) struct TerminalReceivers(BTreeMap<usize, ClassLease>);

impl TerminalReceivers {
    pub(super) fn arrived(&self) -> u64 {
        self.0.values().map(|lease| lease.remote.arrived).sum()
    }

    pub(super) fn settled_epochs(&self) -> u64 {
        self.0.values().map(|lease| lease.remote.settled_epochs).sum()
    }

    pub(super) fn need_frames(&self) -> u64 {
        self.0.values().map(|lease| lease.remote.need_frames).sum()
    }

    pub(super) fn grant_frames(&self) -> u64 {
        self.0.values().map(|lease| lease.remote.grant_frames).sum()
    }
}

struct ClassLease {
    remote: MemberTerminalCredit,
    carriers: usize,
    accepted: u64,
    promised: usize,
    queued: usize,
    waiting: bool,
    // Refill in batches, without asking the writer what each echo will cost.
    window: usize,
}

/// One stream draws from its connection's lease, while keeping its own receive
/// ceiling. The connection driver for the lease can outlive all of its streams.
pub(super) struct TerminalReceive<'a> {
    budget: &'a ChannelBudget,
    control: StreamControl,
    connection: usize,
    prefix: u64,
    accepted_at_start: u64,
}

impl<'a> TerminalReceive<'a> {
    pub(super) fn register(
        budget: &'a std::sync::Arc<ChannelBudget>,
        control: StreamControl,
        prefix: u64,
        accepted_at_start: u64,
    ) -> Self {
        let connection = control.connection_stable_id();
        let start = {
            let mut usage = budget.usage.lock().unwrap();
            let mut start = false;
            let lease = usage
                .terminal_receivers
                .0
                .entry(connection)
                .or_insert_with(|| {
                    start = true;
                    let remote = control.member_terminal_credit();
                    ClassLease {
                        remote,
                        carriers: 0,
                        accepted: remote.arrived - remote.discarded,
                        promised: 0,
                        queued: 0,
                        waiting: false,
                        window: 0,
                    }
                });
            lease.carriers += 1;
            start
        };
        if start {
            let budget = budget.clone();
            let control = control.clone();
            n0_future::task::spawn(async move { drive(budget, control, connection).await });
        }
        Self {
            budget,
            control,
            connection,
            prefix,
            accepted_at_start,
        }
    }

    /// Real outgoing activity can arm the shared return path before the reply.
    pub(super) fn expect_reply(&self) {
        let mut usage = self.budget.usage.lock().unwrap();
        let lease = &usage.terminal_receivers.0[&self.connection];
        if lease.window == 0
            && !lease.remote.recalling
            && usage.terminal_receive_waiters <= usize::from(lease.waiting)
        {
            let lease = usage
                .terminal_receivers
                .0
                .get_mut(&self.connection)
                .unwrap();
            lease.window = TERMINAL_RESERVE_BYTES.min(self.budget.channel_bytes(ChannelClass::Terminal));
            refresh(self.budget, &self.control, &mut usage, self.connection);
        }
    }

    pub(super) fn extend_stream_limit(&self, state: &State) {
        let received_on_carrier = state.progress.accepted - self.accepted_at_start;
        let room = self.budget.channel_bytes(ChannelClass::Terminal) - state.received.len();
        self.control
            .grant_member_receive(self.prefix + received_on_carrier + room as u64);
    }

    pub(super) fn accept(&self, count: usize, usage: &mut Usage) {
        let lease = usage
            .terminal_receivers
            .0
            .get_mut(&self.connection)
            .unwrap();
        assert!(
            count <= lease.promised,
            "terminal arrived beyond the node receive lease"
        );
        lease.accepted += count as u64;
        lease.promised -= count;
        usage.receive_promised -= count;
        usage.terminal_receive_promised -= count;
        let queued = lease.queued.min(count);
        lease.queued -= queued;
        usage.receive_quic -= queued;
    }
}

impl Drop for TerminalReceive<'_> {
    fn drop(&mut self) {
        let mut usage = self.budget.usage.lock().unwrap();
        let lease = usage
            .terminal_receivers
            .0
            .get_mut(&self.connection)
            .unwrap();
        lease.carriers -= 1;
        drop(usage);
        self.budget.notify();
    }
}

fn refresh(
    budget: &ChannelBudget,
    control: &StreamControl,
    usage: &mut Usage,
    connection: usize,
) -> MemberTerminalCredit {
    let remote = control.member_terminal_credit();
    let lease = usage.terminal_receivers.0.get_mut(&connection).unwrap();
    let accounted = lease.accepted + remote.discarded;
    let promised = (remote.granted - accounted) as usize;
    let queued = (remote.arrived - accounted) as usize;
    let refunded = promised < lease.promised;
    usage.receive_promised = usage.receive_promised - lease.promised + promised;
    usage.terminal_receive_promised = usage.terminal_receive_promised - lease.promised + promised;
    usage.receive_quic = usage.receive_quic - lease.queued + queued;
    lease.promised = promised;
    lease.queued = queued;
    lease.remote = remote;

    let requested = remote.requested.saturating_sub(remote.granted) as usize;
    let terminal_reserved = usage.terminal_receive + usage.terminal_receive_promised;
    let forwarding_waits = usage.base_receive_waiters != 0;
    // A forwarding waiter can reclaim borrowed base capacity, but it cannot
    // use any of the first 4 KiB reserved for terminals.
    let others_wait = usage.terminal_receive_waiters > usize::from(lease.waiting)
        || (forwarding_waits && terminal_reserved > TERMINAL_RESERVE_BYTES);
    let total = usage.receive + usage.receive_promised;
    let mut room = budget.policy.node_bytes_per_direction
        .saturating_add(TERMINAL_RESERVE_BYTES).saturating_sub(total);
    if forwarding_waits {
        room = room.min(TERMINAL_RESERVE_BYTES.saturating_sub(terminal_reserved));
    }
    let remaining = (remote.granted - remote.arrived) as usize;
    let demanded_window = requested.min(CHUNK_BYTES).min(budget.channel_bytes(ChannelClass::Terminal));
    if remote.recalling {
        lease.window = 0;
    } else if lease.carriers > 0 && requested > 0 {
        lease.window = lease.window.max(
            demanded_window
                .max(TERMINAL_RESERVE_BYTES)
                .min(budget.channel_bytes(ChannelClass::Terminal)),
        );
    }
    let mut granted = 0;
    if !remote.recalling {
        if lease.carriers == 0
            || (others_wait && requested == 0 && remote.arrived >= remote.requested)
        {
            lease.window = 0;
            if remaining != 0 {
                control.recall_member_terminal_receive();
            }
        } else {
            let refill = if !others_wait && remaining <= lease.window * 3 / 4 {
                lease.window - remaining
            } else {
                0
            };
            granted = requested.max(refill).min(CHUNK_BYTES).min(room);
            if granted > 0 {
                lease.promised += granted;
                usage.receive_promised += granted;
                usage.terminal_receive_promised += granted;
                usage.peak_receive_reserved = usage.peak_receive_reserved.max(total + granted);
                control.grant_member_terminal_receive(remote.granted + granted as u64);
            }
        }
    }
    let waiting = lease.carriers > 0 && requested > granted && room <= granted;
    let changed_waiting = waiting != lease.waiting;
    if changed_waiting {
        usage.terminal_receive_waiters =
            usage.terminal_receive_waiters - usize::from(lease.waiting) + usize::from(waiting);
        lease.waiting = waiting;
    }
    if refunded || changed_waiting {
        budget.notify();
    }
    remote
}

async fn drive(budget: std::sync::Arc<ChannelBudget>, control: StreamControl, connection: usize) {
    let mut updates = budget.changed.subscribe();
    let closed = control.connection_closed();
    tokio::pin!(closed);
    let mut disconnected = false;
    loop {
        updates.borrow_and_update();
        let previous = {
            let mut usage = budget.usage.lock().unwrap();
            let previous =
                (!disconnected).then(|| refresh(&budget, &control, &mut usage, connection));
            let lease = &usage.terminal_receivers.0[&connection];
            if lease.carriers == 0
                && (disconnected || (lease.promised == 0 && !lease.remote.recalling))
            {
                let lease = usage.terminal_receivers.0.remove(&connection).unwrap();
                usage.receive_promised -= lease.promised;
                usage.terminal_receive_promised -= lease.promised;
                usage.receive_quic -= lease.queued;
                usage.terminal_receive_waiters -= usize::from(lease.waiting);
                drop(usage);
                budget.notify();
                return;
            }
            previous
        };
        if let Some(previous) = previous {
            tokio::select! {
                biased;
                _ = &mut closed => disconnected = true,
                _ = control.member_terminal_credit_changed(previous) => {}
                _ = updates.changed() => {}
            }
        } else {
            let _ = updates.changed().await;
        }
    }
}

//! Admission and reduction only. The driver owns execution and performs an
//! exclusive command to completion before asking for another dispatch.

use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NodeEpoch(u64);

impl NodeEpoch {
    #[cfg(all(windows, feature = "host-runtime"))]
    pub(crate) fn share_owner(self) -> [u8; 16] {
        // The receiver is a singleton. Its incarnation must not repeat on
        // process restart, even when the new node has the same epoch.
        static OWNER: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();
        let mut id = *OWNER.get_or_init(|| {
            windows::core::GUID::new()
                .expect("Windows share owner GUID")
                .to_u128()
                .to_le_bytes()
        });
        for (byte, epoch) in id.iter_mut().zip(self.0.to_le_bytes()) {
            *byte ^= epoch;
        }
        id
    }

    pub(super) fn advance(&mut self) {
        self.0 += 1;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ticket {
    epoch: NodeEpoch,
    id: u64,
}

#[derive(PartialEq, Eq)]
pub(super) enum Class<K> {
    Exclusive,
    // Short owner-only reductions (including starting a tracked feature).
    Immediate,
    Object(K),
    Refresh,
    Shutdown,
}

pub(super) trait Command {
    type Key: Eq;
    fn class(&self) -> Class<Self::Key>;
    fn reject(self);
}

pub(super) enum Dispatch<A> {
    Owner(A),
    Start(Ticket, A),
    Shutdown(A),
}

pub(super) struct CommandLoop<A: Command> {
    epoch: NodeEpoch,
    sequence: u64,
    accepting: bool,
    exit_only: bool,
    queue: VecDeque<(Class<A::Key>, A)>,
    running: Vec<(Ticket, Class<A::Key>)>,
}

impl<A: Command> CommandLoop<A> {
    // One additional slot is reserved for explicit refreshes. Periodic
    // observations are independent of this budget.
    const SLOTS: usize = 4;

    pub(super) fn new() -> Self {
        Self {
            epoch: NodeEpoch::default(),
            sequence: 0,
            accepting: true,
            exit_only: false,
            queue: VecDeque::new(),
            running: Vec::new(),
        }
    }

    pub(super) fn epoch(&self) -> NodeEpoch {
        self.epoch
    }

    // Feature waiters share the ticket sequence, but do not occupy write slots.
    pub(super) fn issue_ticket(&mut self) -> Ticket {
        self.sequence += 1;
        Ticket {
            epoch: self.epoch,
            id: self.sequence,
        }
    }

    pub(super) fn can_publish(&self, ticket: Ticket) -> bool {
        self.accepting && !self.exit_only && ticket.epoch == self.epoch
    }

    pub(super) fn idle(&self) -> bool {
        self.running.is_empty() && self.queue.is_empty()
    }

    pub(super) fn submit(&mut self, epoch: NodeEpoch, action: A) -> bool {
        // Exit belongs to this process, even if an exclusive open installed
        // a new node between enqueue and admission. No edit crosses that fence.
        let class = action.class();
        if !self.accepting || (class != Class::Shutdown && (self.exit_only || epoch != self.epoch))
        {
            action.reject();
            return false;
        }
        if class == Class::Shutdown {
            self.request_shutdown();
        }
        self.queue.push_back((class, action));
        true
    }

    pub(super) fn dispatch(&mut self) -> Option<Dispatch<A>> {
        let busy = self
            .running
            .iter()
            .filter(|(_, class)| matches!(class, Class::Object(_)))
            .count();
        for (index, (class, _)) in self.queue.iter().enumerate() {
            match class {
                Class::Shutdown => {
                    return Some(Dispatch::Shutdown(self.queue.pop_front()?.1));
                }
                Class::Immediate => {
                    return Some(Dispatch::Owner(self.queue.remove(index)?.1));
                }
                Class::Exclusive => {
                    // A barrier cannot overtake earlier writes or be overtaken.
                    return (index == 0 && self.running.is_empty())
                        .then(|| Dispatch::Owner(self.queue.pop_front().unwrap().1));
                }
                Class::Object(_) if busy == Self::SLOTS => continue,
                _ if self.running.iter().any(|(_, active)| active == class) => continue,
                _ => {}
            }
            let (class, action) = self.queue.remove(index)?;
            let ticket = self.issue_ticket();
            self.running.push((ticket, class));
            return Some(Dispatch::Start(ticket, action));
        }
        None
    }

    pub(super) fn complete<T>(&mut self, ticket: Ticket, outcome: T) -> Option<T> {
        if !self.can_publish(ticket) {
            return None;
        }
        let index = self.running.iter().position(|(id, _)| *id == ticket)?;
        self.running.swap_remove(index);
        Some(outcome)
    }

    // Forget queued intents and outstanding notifications, not the remote
    // effects of requests already delivered. Never replay them on a new node.
    pub(super) fn advance_epoch(&mut self) {
        self.epoch.advance();
        self.running.clear();
        for (_, action) in self.queue.drain(..) {
            action.reject();
        }
    }

    pub(super) fn request_shutdown(&mut self) {
        self.accepting = false;
        self.advance_epoch();
    }

    pub(super) fn exit_only(&self) -> bool {
        self.exit_only
    }

    pub(super) fn retry_exit_only(&mut self) {
        self.exit_only = true;
        self.accepting = true;
    }

    pub(super) fn resume_after_failed_shutdown(&mut self) {
        self.accepting = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Intent {
        Write(u8, bool),
        Refresh,
        Inspect,
        Replace,
        Quit,
    }

    impl Command for Intent {
        type Key = u8;
        fn reject(self) {}

        fn class(&self) -> Class<u8> {
            match self {
                Self::Write(key, _) => Class::Object(*key),
                Self::Refresh => Class::Refresh,
                Self::Inspect => Class::Immediate,
                Self::Replace => Class::Exclusive,
                Self::Quit => Class::Shutdown,
            }
        }
    }

    use Intent::*;

    fn start(commands: &mut CommandLoop<Intent>, expected: Intent) -> Ticket {
        let Some(Dispatch::Start(ticket, action)) = commands.dispatch() else {
            panic!("expected {expected:?}");
        };
        assert_eq!(action, expected);
        ticket
    }

    #[test]
    fn fifo_per_object_with_reserved_refresh_and_shutdown_priority() {
        let mut commands = CommandLoop::new();
        let epoch = commands.epoch();
        commands.submit(epoch, Write(0, true));
        let first = start(&mut commands, Write(0, true));
        commands.submit(epoch, Write(0, false));
        for key in 1..4 {
            commands.submit(epoch, Write(key, true));
            start(&mut commands, Write(key, true));
        }
        commands.submit(epoch, Write(4, true));
        commands.submit(epoch, Refresh);
        start(&mut commands, Refresh);
        commands.submit(epoch, Inspect);
        assert!(matches!(
            commands.dispatch(),
            Some(Dispatch::Owner(Inspect))
        ));
        assert!(commands.dispatch().is_none());
        assert_eq!(commands.complete(first, 1), Some(1));
        let second = start(&mut commands, Write(0, false));
        assert_eq!(commands.complete(first, 2), None);
        commands.submit(epoch, Replace);
        commands.submit(epoch, Quit);
        assert!(!commands.submit(commands.epoch(), Refresh));
        assert!(matches!(
            commands.dispatch(),
            Some(Dispatch::Shutdown(Quit))
        ));
        assert_eq!(commands.complete(second, 3), None);
        assert!(commands.idle());
        commands.resume_after_failed_shutdown();
        assert!(commands.submit(commands.epoch(), Quit));
    }

    #[test]
    fn process_exit_survives_open_and_cleanup_does_not_restore_edits() {
        let mut commands = CommandLoop::new();
        let opening = commands.epoch();
        commands.advance_epoch();
        assert!(!commands.submit(opening, Write(1, true)));
        assert!(commands.submit(opening, Quit));
        assert!(matches!(
            commands.dispatch(),
            Some(Dispatch::Shutdown(Quit))
        ));
        commands.retry_exit_only();
        assert!(!commands.submit(commands.epoch(), Refresh));
        assert!(commands.submit(commands.epoch(), Quit));
    }

    #[test]
    fn replacement_is_a_barrier_and_old_work_cannot_publish_or_unlock_a_new_job() {
        let mut commands = CommandLoop::new();
        let old = commands.epoch();
        commands.submit(old, Write(0, true));
        let first = start(&mut commands, Write(0, true));
        commands.submit(old, Replace);
        commands.submit(old, Write(1, true));
        assert!(commands.dispatch().is_none());
        commands.complete(first, ());
        assert!(matches!(
            commands.dispatch(),
            Some(Dispatch::Owner(Replace))
        ));
        commands.advance_epoch();
        assert!(commands.idle());
        assert!(!commands.submit(old, Write(1, false)));
        commands.submit(commands.epoch(), Write(0, true));
        let stale = start(&mut commands, Write(0, true));
        commands.advance_epoch();
        commands.submit(commands.epoch(), Write(0, false));
        let current = start(&mut commands, Write(0, false));
        assert_eq!(commands.complete(stale, "old network"), None);
        assert!(!commands.idle());
        assert_eq!(
            commands.complete(current, "new network"),
            Some("new network")
        );
    }
}

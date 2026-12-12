use crate::service_policy::GuestPhase;
use tokio::sync::watch;

/// Keep the last applied phase and its revision under the same watch lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StateCursor {
    pub revision: u64,
    guest: Option<GuestPhase>,
}

impl StateCursor {
    fn advance(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}

/// A runtime-scoped cursor. A fresh starting point also makes a cursor from
/// a previously closed instance immediately eligible for a new snapshot.
#[derive(Clone)]
pub struct StateChanges(watch::Sender<StateCursor>);

impl Default for StateChanges {
    fn default() -> Self {
        Self(watch::Sender::new(StateCursor {
            revision: rand::random(),
            guest: None,
        }))
    }
}

impl StateChanges {
    pub fn publish(&self) {
        self.0.send_modify(StateCursor::advance);
    }

    /// Sample the installed membership on reads, commits and clock ticks.
    /// A revision that also changes the guest phase counts as one change.
    pub fn publish_membership(&self, revision_changed: bool, guest: Option<GuestPhase>) {
        self.0.send_if_modified(|cursor| {
            if !revision_changed && cursor.guest == guest {
                return false;
            }
            cursor.guest = guest;
            cursor.advance();
            true
        });
    }

    pub fn cursor(&self) -> u64 {
        self.0.borrow().revision
    }

    pub fn subscribe(&self) -> watch::Receiver<StateCursor> {
        self.0.subscribe()
    }
}

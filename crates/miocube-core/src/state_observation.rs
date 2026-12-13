use crate::service_policy::GuestPhase;
use tokio::sync::watch;

/// Keep the last applied phase and its revision under the same watch lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StateCursor {
    pub revision: u64,
    guest: Option<GuestPhase>,
    next_expiry: Option<u64>,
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
            next_expiry: None,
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
        self.publish_sample(revision_changed, guest, None);
    }

    /// Sample ledger.next_guest_expiry(now) at the same instant as the rows.
    /// On a clock tick the next future boundary moves even if no record was
    /// written. Membership-only reads must not reset that observation.
    pub fn publish_inventory(
        &self,
        revision_changed: bool,
        guest: Option<GuestPhase>,
        next_expiry: Option<u64>,
    ) {
        self.publish_sample(revision_changed, guest, Some(next_expiry));
    }

    fn publish_sample(
        &self,
        revision_changed: bool,
        guest: Option<GuestPhase>,
        expiry: Option<Option<u64>>,
    ) {
        self.0.send_if_modified(|cursor| {
            let next_expiry = expiry.unwrap_or(cursor.next_expiry);
            if !revision_changed && cursor.guest == guest && cursor.next_expiry == next_expiry {
                return false;
            }
            cursor.next_expiry = next_expiry;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn managed_expiry_wakes_a_non_guest_once_without_a_write() {
        let changes = StateChanges::default();
        changes.publish_inventory(true, None, Some(10));
        let before = changes.cursor();
        changes.publish_membership(false, None);
        changes.publish_inventory(false, None, Some(10));
        assert_eq!(before, changes.cursor());
        changes.publish_inventory(false, None, Some(20));
        assert_eq!(changes.cursor(), before.wrapping_add(1));
        changes.publish_inventory(false, None, None);
        assert_eq!(changes.cursor(), before.wrapping_add(2));
    }
}

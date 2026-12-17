//! One interface's enhanced UDP slot. A protected offer may yield before it does work.

use std::{
    collections::HashSet,
    io,
    sync::{Arc, Mutex},
};

use super::{CancellationToken, Instant, busy, remaining};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Priority {
    Maintenance,
    Business,
}

#[derive(Debug, Default)]
pub(super) struct Slot(Arc<Mutex<State>>, tokio::sync::watch::Sender<bool>);

#[derive(Debug, Default)]
struct State {
    active: Option<Active>,
    business: Arc<HashSet<usize>>,
}

fn has_other_business(business: &HashSet<usize>, connection: usize) -> bool {
    business.iter().any(|&id| id != connection)
}

#[derive(Debug)]
struct Active {
    holder: Arc<Holder>,
    committed: bool,
}

#[derive(Debug)]
struct Holder {
    local: [u8; 32],
    peer: [u8; 32],
    connection: usize,
    outgoing: bool,
    priority: Priority,
    yielded: CancellationToken,
}

pub(super) struct Reservation {
    slot: Arc<Slot>,
    physical: super::super::physical::MemberPunching,
    holder: Arc<Holder>,
}

impl Slot {
    pub(super) fn foreground(&self) -> tokio::sync::watch::Receiver<bool> {
        self.1.subscribe()
    }

    pub(super) fn business_changed(&self, connection: usize, active: bool) -> Arc<HashSet<usize>> {
        let mut state = self.0.lock().expect("member UDP slot");
        let mut next = (*state.business).clone();
        if active {
            next.insert(connection);
        } else {
            next.remove(&connection);
        }
        let business = Arc::new(next);
        self.update_business(&mut state, business.clone());
        business
    }

    pub(super) fn business_snapshot(&self) -> Arc<HashSet<usize>> {
        self.0.lock().expect("member UDP slot").business.clone()
    }

    #[cfg(test)]
    pub(super) fn business_count(&self) -> usize {
        self.0.lock().expect("member UDP slot").business.len()
    }

    pub(super) fn set_business(&self, business: Arc<HashSet<usize>>) {
        let mut state = self.0.lock().expect("member UDP slot");
        self.update_business(&mut state, business);
    }

    fn update_business(&self, state: &mut State, business: Arc<HashSet<usize>>) {
        state.business = business;
        if state.active.as_ref().is_some_and(|active| {
            !active.committed
                && active.holder.priority == Priority::Maintenance
                && has_other_business(&state.business, active.holder.connection)
        }) {
            Self::yield_active(state);
        }
        let active = !state.business.is_empty();
        self.1.send_if_modified(|previous| {
            let changed = *previous != active;
            *previous = active;
            changed
        });
    }

    fn yield_active(state: &mut State) {
        let old = state.active.take().expect("active UDP reservation");
        tracing::debug!(
            stable_id = old.holder.connection,
            peer = ?old.holder.peer,
            outgoing = old.holder.outgoing,
            "member UDP slot yielded before work"
        );
        old.holder.yielded.cancel();
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        physical: super::super::physical::MemberPunching,
        scope: &super::LearningScope,
        connection: usize,
        outgoing: bool,
        priority: Priority,
        deadline: Instant,
    ) -> io::Result<Reservation> {
        let mut state = self.0.lock().expect("member UDP slot");
        remaining(deadline)?;
        if priority == Priority::Maintenance && has_other_business(&state.business, connection) {
            return Err(busy());
        }
        if let Some(active) = &state.active {
            let holder = &active.holder;
            let crossed = !outgoing && holder.outgoing && holder.peer == scope.remote;
            if crossed {
                tracing::debug!(
                    stable_id = connection,
                    occupied_by = holder.connection,
                    peer = ?scope.remote,
                    committed = active.committed,
                    "member UDP crossed offers"
                );
            }
            let wins = priority > holder.priority
                || (priority == holder.priority && crossed && scope.remote < holder.local);
            if active.committed || !wins {
                return Err(busy());
            }
            Self::yield_active(&mut state);
        }
        let holder = Arc::new(Holder {
            local: scope.local,
            peer: scope.remote,
            connection,
            outgoing,
            priority,
            yielded: CancellationToken::new(),
        });
        tracing::debug!(stable_id = connection, peer = ?scope.remote, outgoing, ?priority, "member UDP slot reserved");
        state.active = Some(Active {
            holder: holder.clone(),
            committed: false,
        });
        Ok(Reservation {
            slot: self.clone(),
            physical,
            holder,
        })
    }
}

impl Reservation {
    pub(super) fn release_physical(&self) {
        let mut state = self.slot.0.lock().expect("member UDP slot");
        if state
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(&active.holder, &self.holder))
        {
            state.active = None;
        }
        drop(state);
        self.physical.finish();
    }
    pub(super) fn yielded(&self) -> &CancellationToken {
        &self.holder.yielded
    }

    pub(super) fn commit(&self) -> io::Result<()> {
        let mut state = self.slot.0.lock().expect("member UDP slot");
        let active = state
            .active
            .as_mut()
            .filter(|active| Arc::ptr_eq(&active.holder, &self.holder))
            .ok_or_else(busy)?;
        active.committed = true;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self.slot.0.lock().expect("member UDP slot");
        if state
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(&active.holder, &self.holder))
        {
            state.active = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_stays_blocked_until_all_foreground_work_leaves() {
        let global = Slot::default();
        assert_eq!(global.business_changed(1, true).len(), 1);
        assert_eq!(global.business_changed(2, true).len(), 2);

        let exit = Slot::default();
        exit.set_business(global.business_snapshot());
        assert_eq!(exit.business_count(), 2);

        exit.set_business(global.business_changed(1, false));
        assert!(*exit.foreground().borrow());
        exit.set_business(global.business_changed(2, false));
        assert!(!*exit.foreground().borrow());
    }

    #[test]
    fn same_connection_business_does_not_yield_own_uncommitted_maintenance() {
        let mut business = HashSet::new();
        assert!(!has_other_business(&business, 10));
        business.insert(10);
        assert!(!has_other_business(&business, 10));
        assert!(has_other_business(&business, 20));
        business.insert(20);
        assert!(has_other_business(&business, 10));
    }
}

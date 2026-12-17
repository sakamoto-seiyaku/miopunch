//! Stream activity and idle retention on a shared member connection.

use std::collections::HashMap;

use super::{Arc, Connection, Duration, Instant, Mutex, SendStream, Weak, io, time, watch};

#[cfg(not(wasm_browser))]
use super::udp;

/// Lifetime policy for a shared member connection without a business stream.
#[derive(Clone, Copy, Debug)]
pub enum MemberRetention {
    /// Release the connection after this much idle time.
    IdleTimeout(Duration),
    /// Keep up to this many idle peers at this endpoint.
    Standby(usize),
}

#[derive(Default, Debug)]
pub(super) struct StandbyPool(Mutex<HashMap<usize, Weak<Activity>>>);

// The weak pointer keeps its allocation (and therefore the key) unique
// until removed. All membership changes take the pool before activity.
#[cfg(not(wasm_browser))]
const VN_IDLE: Duration = Duration::from_secs(5);

impl StandbyPool {
    pub(super) fn occupancy(&self) -> usize {
        self.0
            .lock()
            .expect("member standby pool")
            .values()
            .filter_map(Weak::upgrade)
            .filter(|activity| {
                let state = activity.state.lock().expect("member activity lock");
                state.enrolled && state.idle()
            })
            .count()
    }
}

#[derive(Debug)]
pub(in crate::endpoint) struct Activity {
    state: Mutex<ActivityState>,
    business: watch::Sender<bool>,
    concurrent_business: watch::Sender<bool>,
    #[cfg(not(wasm_browser))]
    connection_id: usize,
    #[cfg(not(wasm_browser))]
    planner: Arc<udp::Planner>,
    standby: Option<(Arc<StandbyPool>, usize, Connection)>,
    path_activity: watch::Sender<bool>,
    #[cfg(not(wasm_browser))]
    vn_started: tokio::sync::Notify,
}

#[derive(Debug)]
struct ActivityState {
    idle_since: Option<Instant>,
    holders: usize,
    channels: HashMap<ChannelKey, ChannelHolders>,
    checks: usize,
    used: bool,
    handoff: bool,
    ended: bool,
    enrolled: bool,
    vn_until: Option<Instant>,
}

impl ActivityState {
    fn idle(&self) -> bool {
        !self.ended && self.holders == 0 && self.vn_until.is_none()
    }
}

/// A paired service's identifier is scoped to its initiator on this connection.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ChannelKey {
    service: u8,
    id: [u8; 16],
    initiator: noq::Side,
}

#[derive(Debug)]
struct ChannelHolders {
    first: noq::StreamId,
    count: usize,
}

impl Activity {
    pub(super) fn new(
        #[cfg(not(wasm_browser))] connection_id: usize,
        #[cfg(not(wasm_browser))] planner: Arc<udp::Planner>,
        standby: Option<(Arc<StandbyPool>, usize, Connection)>,
    ) -> Self {
        Self {
            state: Mutex::new(ActivityState {
                idle_since: Some(Instant::now()),
                holders: 0,
                channels: HashMap::new(),
                checks: 0,
                used: false,
                handoff: true,
                ended: false,
                enrolled: false,
                vn_until: None,
            }),
            business: watch::Sender::default(),
            concurrent_business: watch::Sender::default(),
            #[cfg(not(wasm_browser))]
            connection_id,
            #[cfg(not(wasm_browser))]
            planner,
            standby,
            path_activity: watch::Sender::default(),
            #[cfg(not(wasm_browser))]
            vn_started: tokio::sync::Notify::new(),
        }
    }

    pub(in crate::endpoint) fn business_activity(&self) -> watch::Receiver<bool> {
        self.business.subscribe()
    }

    pub(in crate::endpoint) fn concurrent_business(&self) -> watch::Receiver<bool> {
        self.concurrent_business.subscribe()
    }

    pub(in crate::endpoint) fn path_activity(&self) -> watch::Receiver<bool> {
        self.path_activity.subscribe()
    }

    pub(super) fn permits_path_work(&self) -> bool {
        *self.path_activity.borrow()
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(super) fn test_business_holders(&self) -> (usize, usize) {
        let state = self.state.lock().expect("member activity lock");
        let carriers = state.holders - state.channels.len()
            + state
                .channels
                .values()
                .map(|group| group.count)
                .sum::<usize>();
        (state.holders, carriers)
    }

    pub(super) fn idle_since(&self) -> Option<Instant> {
        self.state.lock().expect("member activity lock").idle_since
    }

    // A standby TCP traversal yields when another session needs the node's budget.
    #[cfg(not(wasm_browser))]
    pub(super) async fn wait_for_foreground_elsewhere(&self) {
        if self.standby.is_none() {
            return std::future::pending().await;
        }
        let mut foreground = self.planner.foreground();
        let mut local = self.business_activity();
        loop {
            let busy = *foreground.borrow_and_update();
            if busy && self.idle_since().is_some() {
                return;
            }
            tokio::select! {
                _ = foreground.changed() => {},
                _ = local.changed() => {},
            }
        }
    }

    fn set_business_holders(&self, holders: usize, state: &mut ActivityState) {
        let previous = std::mem::replace(&mut state.holders, holders);
        let active = holders != 0;
        if (previous != 0) != active {
            if !state.ended {
                state.used |= active;
                state.idle_since = if active { None } else { Some(Instant::now()) };
            }
            #[cfg(not(wasm_browser))]
            self.planner.business_changed(self.connection_id, active);
            self.business.send_replace(active);
            // The standby pool owns path eligibility while its sessions are idle.
            if !state.ended && (active || self.standby.is_none()) {
                self.path_activity.send_replace(active);
            }
        }
        if (previous >= 2) != (holders >= 2) {
            self.concurrent_business.send_replace(holders >= 2);
        }
    }

    fn unlink(&self) {
        let Some((pool, _, _)) = &self.standby else {
            return;
        };
        let mut members = pool.0.lock().expect("member standby pool");
        let mut state = self.state.lock().expect("member activity lock");
        // A concurrent final release may already have re-enrolled us.
        if !state.idle() {
            members.remove(&(self as *const Self as usize));
            state.enrolled = false;
        }
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn record_vn_activity(&self) {
        if self
            .standby
            .as_ref()
            .is_none_or(|(_, limit, _)| *limit == usize::MAX)
        {
            return;
        }
        let mut state = self.state.lock().expect("member activity lock");
        if !state.ended && state.vn_until.replace(Instant::now() + VN_IDLE).is_none() {
            drop(state);
            self.unlink();
            self.vn_started.notify_one();
        }
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn clear_vn_activity(self: &Arc<Self>) {
        let was_active = self
            .state
            .lock()
            .expect("member activity lock")
            .vn_until
            .take()
            .is_some();
        if was_active {
            self.offer_standby();
        }
    }

    #[cfg(not(wasm_browser))]
    async fn expire_vn(self: &Arc<Self>) {
        loop {
            self.vn_started.notified().await;
            loop {
                let deadline = self.state.lock().expect("member activity lock").vn_until;
                let Some(deadline) = deadline else { break };
                time::sleep_until(deadline).await;
                let mut state = self.state.lock().expect("member activity lock");
                if state.vn_until == Some(deadline) {
                    state.vn_until = None;
                    drop(state);
                    self.offer_standby();
                    break;
                }
            }
        }
    }

    pub(super) fn end(&self) {
        let mut state = self.state.lock().expect("member activity lock");
        state.ended = true;
        state.channels.clear();
        self.set_business_holders(0, &mut state);
        state.vn_until = None;
        drop(state);
        self.unlink();
    }

    pub(super) fn lease_maintenance(
        self: &Arc<Self>,
        send: &SendStream,
    ) -> io::Result<Option<ActivityLease>> {
        if self.standby.is_none() {
            return Ok(None);
        }
        let mut state = self.state.lock().expect("member activity lock");
        if state.ended {
            return Err(io::ErrorKind::NotConnected.into());
        }
        state.handoff = false;
        state.checks += 1;
        #[cfg(not(wasm_browser))]
        let kind =
            ActivityLeaseKind::Maintenance(tokio::runtime::Handle::current(), send.control());
        #[cfg(wasm_browser)]
        let kind = ActivityLeaseKind::Maintenance(send.control());
        Ok(Some(ActivityLease {
            activity: self.clone(),
            kind,
        }))
    }

    pub(super) fn lease_business(
        self: &Arc<Self>,
        send: &SendStream,
        channel: Option<(u8, [u8; 16])>,
    ) -> io::Result<ActivityLease> {
        let mut state = self.state.lock().expect("member activity lock");
        if state.ended {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let key = channel.map(|(service, id)| ChannelKey {
            service,
            id,
            initiator: send.id().initiator(),
        });
        let existing = key.and_then(|key| state.channels.get_mut(&key));
        let new_business = if let Some(holders) = existing {
            send.mark_business_carrier(holders.first)
                .map_err(io::Error::other)?;
            holders.count += 1;
            false
        } else {
            send.mark_business().map_err(io::Error::other)?;
            if let Some(key) = key {
                state.channels.insert(
                    key,
                    ChannelHolders {
                        first: send.id(),
                        count: 1,
                    },
                );
            }
            true
        };
        state.handoff = false;
        if new_business {
            self.set_business_holders(state.holders + 1, &mut state);
        }
        let unlink = state.enrolled;
        drop(state);
        if unlink {
            self.unlink();
        }
        Ok(ActivityLease {
            activity: self.clone(),
            kind: ActivityLeaseKind::Business {
                carrier: send.control(),
                channel: key,
            },
        })
    }

    fn finish_business(
        self: &Arc<Self>,
        carrier: &noq::StreamControl,
        channel: Option<ChannelKey>,
    ) {
        let mut state = self.state.lock().expect("member activity lock");
        carrier.release_business();
        if state.ended {
            return;
        }
        if let Some(key) = channel {
            let holders = state.channels.get_mut(&key).expect("live channel lease");
            holders.count -= 1;
            if holders.count != 0 {
                return;
            }
            state.channels.remove(&key);
        }
        self.set_business_holders(state.holders - 1, &mut state);
        if state.holders == 0 {
            // Pool enrollment takes the pool lock before any activity lock.
            drop(state);
            self.offer_standby();
        }
    }

    pub(super) async fn retain(
        self: &Arc<Self>,
        connection: &Connection,
        retention: MemberRetention,
        handoff_timeout: Duration,
    ) {
        let MemberRetention::IdleTimeout(budget) = retention else {
            // An overflow dial has time to deliver its first stream. Abandoned
            // handoffs must eventually release their transport as well.
            #[cfg(not(wasm_browser))]
            let mut expiration = std::pin::pin!(self.expire_vn());
            #[cfg(not(wasm_browser))]
            tokio::select! {
                _ = time::sleep(handoff_timeout) => {},
                _ = &mut expiration => unreachable!(),
            }
            #[cfg(wasm_browser)]
            time::sleep(handoff_timeout).await;
            self.finish_handoff();
            #[cfg(not(wasm_browser))]
            expiration.await;
            return std::future::pending().await;
        };
        let mut changed = self.business_activity();
        loop {
            let idle_since = self.idle_since();
            if let Some(since) = idle_since {
                if time::timeout(
                    (since + budget).saturating_duration_since(Instant::now()),
                    changed.changed(),
                )
                .await
                .is_err()
                {
                    let state = self.state.lock().expect("member activity lock");
                    if state.idle_since == Some(since) {
                        connection.close(0u32.into(), b"member connection idle");
                        return;
                    }
                }
            } else {
                let _ = changed.changed().await;
            }
        }
    }

    pub(super) fn offer_standby(self: &Arc<Self>) {
        let Some((pool, limit, _)) = &self.standby else {
            return;
        };
        let mut members = pool.0.lock().expect("member standby pool");
        let mut state = self.state.lock().expect("member activity lock");
        if !state.idle() || state.enrolled {
            return;
        }
        if members.len() >= *limit {
            members.retain(|_, entry| {
                let Some(other) = entry.upgrade() else {
                    return false;
                };
                let mut other = other.state.lock().expect("member activity lock");
                other.enrolled = other.idle();
                other.enrolled
            });
        }
        if members.len() == *limit && state.used {
            // Maintenance never updates idle_since. Prefer evicting a peer used
            // only for checks, then the least recently used business peer.
            let oldest = members
                .iter()
                .filter_map(|(&i, entry)| {
                    let other = entry.upgrade()?;
                    let other = other.state.lock().expect("member activity lock");
                    Some(((other.used, other.idle_since), i))
                })
                .min();
            if let Some((rank, index)) = oldest
                && (state.used, state.idle_since) > rank
            {
                if let Some(other) = members.remove(&index).and_then(|entry| entry.upgrade()) {
                    let mut victim = other.state.lock().expect("member activity lock");
                    victim.enrolled = false;
                    other.release_overflow(&mut victim);
                }
            }
        }
        if members.len() < *limit {
            members.insert(Arc::as_ptr(self) as usize, Arc::downgrade(self));
            state.enrolled = true;
            self.path_activity.send_if_modified(|eligible| {
                let changed = !*eligible;
                *eligible = true;
                changed
            });
        } else {
            self.release_overflow(&mut state);
        }
    }

    fn release_overflow(&self, state: &mut ActivityState) {
        if !state.idle() {
            return;
        }
        self.path_activity.send_if_modified(|eligible| {
            let changed = *eligible;
            *eligible = false;
            changed
        });
        if !state.handoff && state.checks == 0 {
            state.ended = true;
            self.standby
                .as_ref()
                .expect("standby connection")
                .2
                .close(0u32.into(), b"member standby full");
        }
    }

    fn finish_check(self: &Arc<Self>) {
        let mut state = self.state.lock().expect("member activity lock");
        state.checks -= 1;
        if !state.enrolled && state.idle() {
            drop(state);
            self.offer_standby();
        }
    }

    fn finish_handoff(self: &Arc<Self>) {
        self.state.lock().expect("member activity lock").handoff = false;
        self.offer_standby();
    }
}

#[derive(Debug)]
pub(super) struct ActivityLease {
    activity: Arc<Activity>,
    kind: ActivityLeaseKind,
}

#[derive(Debug)]
enum ActivityLeaseKind {
    Business {
        carrier: noq::StreamControl,
        channel: Option<ChannelKey>,
    },
    #[cfg(not(wasm_browser))]
    Maintenance(tokio::runtime::Handle, noq::StreamControl),
    #[cfg(wasm_browser)]
    Maintenance(noq::StreamControl),
}

impl Drop for ActivityLease {
    fn drop(&mut self) {
        let activity = &self.activity;
        match &self.kind {
            ActivityLeaseKind::Business { carrier, channel } => {
                activity.finish_business(carrier, *channel);
            }
            #[cfg(not(wasm_browser))]
            ActivityLeaseKind::Maintenance(runtime, control) => {
                let activity = activity.clone();
                let control = control.clone();
                runtime.spawn(async move {
                    let _ = control.stopped().await;
                    activity.finish_check();
                });
            }
            #[cfg(wasm_browser)]
            ActivityLeaseKind::Maintenance(control) => {
                let activity = activity.clone();
                let control = control.clone();
                n0_future::task::spawn(async move {
                    let _ = control.stopped().await;
                    activity.finish_check();
                });
            }
        }
    }
}

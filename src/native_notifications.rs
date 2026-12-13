//! Private, memory-only notification bridge. The policy publisher, host and
//! both halves of every paired channel enter the same synchronous gate.
use crate::{
    business_channel::{
        BusinessChannel, ChannelClass, ChannelContext, ChannelError, ChannelFailure, ChannelReader,
        ChannelWriter, RecoveryExpired,
    },
    channel_stream::{BoundChannel, ReplacementSlot},
    forwarding::ChannelReady,
    native_client::ClientError,
    native_member_services::{MemberService, ServiceTransport},
    native_migration::MigrationDriver,
    resources::ResourceEndpoint,
    service_policy::{Service, ServiceAccess},
};
use iroh::{EndpointAddr, EndpointId};
use miocube_core::notifications::{
    Direction, MAX_APP_BYTES, MAX_SUBSCRIPTIONS, NotificationAccess, NotificationEffect,
    NotificationInput as Input, NotificationScope as Scope, NotificationSync, NotificationsOpen,
    WireFrame, frame_length,
};
pub use miocube_core::notifications::{NotificationReceipts, Suspension};
use miocube_types::{
    NetworkId, NodeId,
    notifications::{
        NotificationCapabilityState as Capability, NotificationCounter, NotificationHostCommand,
        NotificationHostEvent, NotificationHostStatus, NotificationId, NotificationInvocation,
        NotificationInvocationDecision as Decision, NotificationPreferencesDto,
    },
};
use p2panda_core::VerifyingKey;
use std::{
    collections::{BTreeSet, VecDeque},
    io,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{Notify, mpsc};
use tokio_util::{bytes::Bytes, sync::CancellationToken, task::TaskTracker};

const BRIDGE_CAPACITY: usize = 256;
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const SERVICE: MemberService = MemberService::NotificationsChannel;
// channel_stream::END_CHANNEL is private to core. 2 would request recovery.
const END_CHANNEL: u32 = 1;

#[cfg(any(windows, target_os = "linux", test))]
use {
    miocube_core::notifications::NotificationOrigin,
    miocube_types::notifications::NotificationPostDto,
};

/// Only platform observations can qualify a desktop source. The counters
/// here are temporary; the per-session diff assigns the real pair.
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn desktop_post(
    origin: NotificationOrigin,
    app_id: String,
    app_name: String,
    title: String,
    preview: Option<String>,
) -> Option<NotificationPostDto> {
    if !origin.eligible() || title.trim().is_empty() {
        return None;
    }
    Some(NotificationPostDto {
        lifetime: NotificationCounter(1),
        revision: NotificationCounter(1),
        app_id,
        app_name,
        title: Some(title),
        preview,
        source: origin.source?,
        ongoing: origin.ongoing?,
        foreground_service: origin.foreground_service?,
        clearable: origin.clearable?,
        private_or_hidden: origin.private_or_hidden?,
        sensitive: false,
        single_remote_input: false,
    })
}

pub struct NotificationBridgeHandle {
    pub user_session: NotificationCounter,
    pub events: mpsc::Sender<NotificationHostEvent>,
    pub commands: mpsc::Receiver<NotificationHostCommand>,
}

/// Stable host entry point. Migration replaces the node, never its leases.
pub struct NativeNotifications {
    migration: Weak<MigrationDriver>,
}

impl NativeNotifications {
    pub(crate) fn new(migration: &Arc<MigrationDriver>) -> Arc<Self> {
        Arc::new(Self {
            migration: Arc::downgrade(migration),
        })
    }

    fn runtime(&self) -> Option<Arc<NotificationRuntime>> {
        Some(
            self.migration
                .upgrade()?
                .completed_runtime()
                .notifications
                .clone(),
        )
    }

    pub fn status(&self) -> NotificationHostStatus {
        self.runtime()
            .map(|runtime| runtime.status())
            .unwrap_or_default()
    }

    pub fn set_capabilities(&self, capture: Capability, receive: Capability, popup: Capability) {
        let Some(runtime) = self.runtime() else {
            return;
        };
        let mut gate = runtime.gate.lock().unwrap();
        if (gate.status.capture, gate.status.receive, gate.status.popup)
            == (capture, receive, popup)
        {
            return;
        }
        if (gate.status.capture == Capability::Ready && capture != Capability::Ready)
            || (gate.status.receive == Capability::Ready && receive != Capability::Ready)
        {
            gate.suspend(Suspension::PermissionLost);
        }
        gate.status.capture = capture;
        gate.status.receive = receive;
        gate.status.popup = popup;
        gate.sync.notify_one();
    }

    pub fn attach_bridge(&self) -> NotificationBridgeHandle {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let (events, incoming) = mpsc::channel(BRIDGE_CAPACITY);
        let (outgoing, commands) = mpsc::channel(BRIDGE_CAPACITY);
        let runtime = self.runtime();
        let mut gate = runtime.as_ref().map(|r| r.gate.lock().unwrap());
        let user_session = NotificationCounter(
            NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .expect("notification session exhausted"),
        );
        if let Some(gate) = gate.as_mut()
            && !gate.closed
            && !gate.tray_exit
        {
            gate.suspend(Suspension::UserChanged);
            gate.bridge = Some(Bridge {
                user_session,
                incoming,
                outgoing,
            });
            gate.suspended = false;
            gate.step(Input::Activate { user_session });
            gate.sync.notify_one();
        }
        NotificationBridgeHandle {
            user_session,
            events,
            commands,
        }
    }

    /// Synchronous private-host equivalent of CheckInvocation. Consume the
    /// permit only after dequeue, immediately before checking the OS object.
    pub fn check_invocation(
        &self,
        user_session: NotificationCounter,
        invocation: NotificationInvocation,
    ) -> Decision {
        let Some(runtime) = self.runtime() else {
            return Decision::Denied;
        };
        let mut gate = runtime.gate.lock().unwrap();
        if gate.session() != Some(user_session) {
            return Decision::Denied;
        }
        gate.drain_events();
        gate.check_invocation(user_session, invocation)
    }

    pub fn detach_bridge(&self, user_session: NotificationCounter, reason: Suspension) {
        if let Some(runtime) = self.runtime() {
            let mut gate = runtime.gate.lock().unwrap();
            if gate.session() == Some(user_session) {
                gate.suspend(reason);
            }
        }
    }

    pub async fn suspend(&self, reason: Suspension) {
        if let Some(runtime) = self.runtime() {
            runtime.gate.lock().unwrap().suspend(reason);
        }
    }

    pub async fn suspend_for_tray_exit(&self) {
        self.suspend(Suspension::SuspendDesktopAppsForTrayExit)
            .await;
    }

    pub fn restore_after_tray_exit(&self) {
        if let Some(runtime) = self.runtime() {
            let mut gate = runtime.gate.lock().unwrap();
            if gate.tray_exit {
                gate.tray_exit = false;
                gate.suspended = false;
            }
        }
    }
}

struct Bridge {
    user_session: NotificationCounter,
    incoming: mpsc::Receiver<NotificationHostEvent>,
    outgoing: mpsc::Sender<NotificationHostCommand>,
}

type Replacement = (ServiceTransport, BoundChannel, u64);

struct Subscription {
    scope: Scope,
    epoch: Option<NotificationId>,
    revalidate: Option<(NotificationId, NotificationCounter)>,
    active: bool,
    visible: BTreeSet<NotificationId>,
    slot: Option<ReplacementSlot<Replacement>>,
    transport: Option<ServiceTransport>,
    // A reserved pair may be waiting in the slot while the old carrier drains.
    replacement: Option<ServiceTransport>,
    pending: VecDeque<(NotificationCounter, Bytes)>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
    #[cfg(feature = "miocube-test-hooks")]
    hold_reconnect: Option<CancellationToken>,
    #[cfg(feature = "miocube-test-hooks")]
    hold_write: Option<(bool, CancellationToken, CancellationToken)>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.cancel.cancel();
        for transport in self.transport.iter().chain(&self.replacement) {
            transport.abort(END_CHANNEL, b"");
        }
    }
}

// Enforce retention limits even when no signed policy is available yet.
// The core validates the actual choices before granting access.
pub(crate) fn bounded_preferences(value: &NotificationPreferencesDto) -> bool {
    let allow = value.app_allowlist.as_deref().unwrap_or_default();
    let hidden = &value.hidden_app_names;
    let sources = value.app_blocklist.iter().chain(allow);
    value.app_blocklist.len() + allow.len() + hidden.len() <= 128
        && hidden
            .iter()
            .all(|s| !s.is_empty() && s.len() <= MAX_APP_BYTES)
        && sources.clone().all(|s| !s.is_empty() && s.len() <= 256)
        && sources.chain(hidden).map(String::len).sum::<usize>() <= 8192
}

struct Preference {
    peer: NodeId,
    direction: Direction,
    value: NotificationPreferencesDto,
    retry_at: Instant,
}

struct Gate {
    core: NotificationSync,
    access: Arc<ServiceAccess>,
    status: NotificationHostStatus,
    sync: Arc<Notify>,
    bridge: Option<Bridge>,
    preferences: Vec<Preference>,
    subscriptions: Vec<Subscription>,
    generation: u64,
    switch_intent: u64,
    tray_exit: bool,
    suspended: bool,
    closed: bool,
    clock: Clock,
}

// Instant can stop during system sleep. Count a longer elapsed interval
// conservatively; a wall-clock correction must never extend a lease.
struct Clock {
    instant: Instant,
    wall: SystemTime,
    elapsed: Duration,
}

impl Clock {
    fn now_ms(&mut self) -> u64 {
        let instant = Instant::now();
        let wall = SystemTime::now();
        let delta = instant.duration_since(self.instant);
        self.elapsed += delta.max(wall.duration_since(self.wall).unwrap_or_default());
        self.instant = instant;
        self.wall = wall;
        self.elapsed.as_millis() as u64
    }
}

pub(crate) struct NotificationRuntime {
    gate: Arc<Mutex<Gate>>,
    budget: Arc<ChannelContext>,
    tasks: TaskTracker,
    stop: CancellationToken,
}

impl NotificationRuntime {
    pub(crate) fn new(
        network: NetworkId,
        access: Arc<ServiceAccess>,
        enabled: bool,
        budget: Arc<ChannelContext>,
        sync: Arc<Notify>,
    ) -> Arc<Self> {
        let local = NodeId::from_bytes(*access.local.as_bytes());
        Arc::new(Self {
            gate: Arc::new(Mutex::new(Gate {
                core: NotificationSync::new(network, local, rand::random()),
                access,
                status: NotificationHostStatus {
                    enabled,
                    ..Default::default()
                },
                sync,
                bridge: None,
                preferences: Vec::new(),
                subscriptions: Vec::new(),
                generation: 0,
                switch_intent: 0,
                tray_exit: false,
                suspended: false,
                closed: false,
                clock: Clock {
                    instant: Instant::now(),
                    wall: SystemTime::now(),
                    elapsed: Duration::ZERO,
                },
            })),
            budget,
            tasks: TaskTracker::new(),
            stop: CancellationToken::new(),
        })
    }

    pub(crate) fn start(self: &Arc<Self>, resources: &Arc<ResourceEndpoint>) {
        let runtime = Arc::downgrade(self);
        let resources = Arc::downgrade(resources);
        let stop = self.stop.clone();
        self.tasks.spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_millis(25));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = ticks.tick() => {}
                }
                let Some(runtime) = runtime.upgrade() else {
                    break;
                };
                let Some(resources) = resources.upgrade() else {
                    break;
                };
                let mut gate = runtime.gate.lock().unwrap();
                gate.drain_events();
                gate.step(Input::Tick);
                if gate.bridge.is_none() || gate.status.receive != Capability::Ready {
                    continue;
                }
                let now = Instant::now();
                let peers: Vec<_> = gate
                    .preferences
                    .iter()
                    .filter(|p| {
                        p.direction == Direction::Receive && p.value.enabled && now >= p.retry_at
                    })
                    .map(|p| p.peer)
                    .collect();
                for peer in peers {
                    if let Some(flow) = gate.open(peer, Direction::Receive, None) {
                        runtime.spawn(flow, Endpoint::Consumer(resources.clone()));
                    }
                }
            }
        });
    }

    pub(crate) fn status(&self) -> NotificationHostStatus {
        let gate = self.gate.lock().unwrap();
        let mut status = gate.status.clone();
        if gate.bridge.is_none() {
            for capability in [&mut status.capture, &mut status.receive, &mut status.popup] {
                if *capability == Capability::Ready {
                    *capability = if gate.suspended || gate.tray_exit {
                        Capability::Suspended
                    } else {
                        Capability::Detached
                    };
                }
            }
        }
        for sub in &gate.subscriptions {
            if sub.active {
                status.active_subscriptions += 1;
            }
            status.visible_cards += sub.visible.len() as u16;
        }
        status
    }

    pub(crate) fn declaration(&self) -> (bool, bool) {
        let status = self.status();
        let capable = status.capture == Capability::Ready;
        (capable, capable && status.enabled)
    }

    pub(crate) fn begin_switch(&self, enabled: bool) -> u64 {
        let mut gate = self.gate.lock().unwrap();
        gate.switch_intent += 1;
        if !enabled {
            gate.status.enabled = false;
            gate.revoke_all();
            // A receive preference queued before this fence must not reopen
            // the just-cancelled channel on the next tick.
            gate.drain_events();
            gate.preferences
                .retain(|p| p.direction == Direction::Provide);
        }
        gate.switch_intent
    }

    pub(crate) fn prepare_switch(
        &self,
        intent: u64,
        enabled: bool,
        capable: bool,
    ) -> Result<impl FnOnce() + '_, ClientError> {
        let mut gate = self.gate.lock().unwrap();
        if gate.switch_intent != intent
            || gate.closed
            || enabled
                && capable != (gate.bridge.is_some() && gate.status.capture == Capability::Ready)
        {
            return Err("notification switch superseded or host unavailable".into());
        }
        Ok(move || gate.status.enabled = enabled)
    }

    pub(crate) fn enforce_access(&self, access: &Arc<ServiceAccess>) {
        let mut gate = self.gate.lock().unwrap();
        let old = std::mem::replace(&mut gate.access, access.clone());
        let demoted =
            |id| old.auth.is_daily_administrator(id) && !access.auth.is_daily_administrator(id);
        let scopes: Vec<_> = gate.subscriptions.iter().map(|s| s.scope).collect();
        for scope in scopes {
            if demoted(access.local)
                || VerifyingKey::from_bytes(scope.peer.as_bytes()).is_ok_and(demoted)
            {
                // A still-valid member ACL alone cannot resume an old admin session.
                gate.set_preferences(
                    scope.peer,
                    scope.direction,
                    NotificationPreferencesDto::default(),
                );
            } else if !access.notification_permitted(scope) {
                gate.step(Input::Revoke { scope });
            }
        }
    }

    pub(crate) async fn close(&self) {
        self.shutdown();
        self.tasks.wait().await;
    }

    fn shutdown(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.closed = true;
        gate.suspend(Suspension::Detached);
        self.stop.cancel();
        self.tasks.close();
    }
}

impl Drop for NotificationRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Gate {
    fn session(&self) -> Option<NotificationCounter> {
        self.bridge.as_ref().map(|b| b.user_session)
    }

    fn suspend(&mut self, reason: Suspension) {
        self.tray_exit |= reason == Suspension::SuspendDesktopAppsForTrayExit;
        self.suspended = !matches!(reason, Suspension::Detached | Suspension::UserChanged);
        if let Some(user_session) = self.session() {
            self.step(Input::Suspend {
                user_session,
                reason,
            });
            self.bridge = None;
            self.preferences.clear();
            self.sync.notify_one();
        }
    }

    fn revoke_all(&mut self) {
        while let Some(scope) = self.subscriptions.last().map(|s| s.scope) {
            self.step(Input::Revoke { scope });
        }
    }

    fn find(&mut self, scope: Scope) -> Option<&mut Subscription> {
        self.subscriptions.iter_mut().find(|s| s.scope == scope)
    }

    fn authorized(&self, scope: Scope) -> bool {
        self.session() == Some(scope.user_session)
            && self.subscriptions.iter().any(|s| s.scope == scope)
            && self.access.notification_permitted(scope)
    }

    fn access_for(&self, scope: Scope) -> Option<NotificationAccess> {
        let ready = match scope.direction {
            Direction::Provide => self.status.enabled && self.status.capture == Capability::Ready,
            Direction::Receive => self.status.receive == Capability::Ready,
        };
        if !ready || self.session() != Some(scope.user_session) {
            return None;
        }
        let preference = self
            .preferences
            .iter()
            .find(|p| p.peer == scope.peer && p.direction == scope.direction);
        self.access
            .notification_access(scope, preference.map(|p| &p.value))
    }

    fn check_invocation(
        &mut self,
        user_session: NotificationCounter,
        invocation: NotificationInvocation,
    ) -> Decision {
        if self.session() != Some(user_session) {
            return Decision::Denied;
        }
        let Some(sub) = self.subscriptions.iter().find(|s| {
            s.scope.direction == Direction::Provide
                && s.scope.peer == invocation.recipient_device_id
                && s.epoch == Some(invocation.epoch)
        }) else {
            return Decision::Stale;
        };
        let access = self.access_for(sub.scope);
        self.core
            .check_invocation(self.clock.now_ms(), access, invocation)
    }

    fn open(
        &mut self,
        peer: NodeId,
        direction: Direction,
        slot: Option<ReplacementSlot<Replacement>>,
    ) -> Option<Flow> {
        let bridge = self.bridge.as_ref()?;
        let user_session = bridge.user_session;
        if bridge.outgoing.capacity() <= MAX_SUBSCRIPTIONS
            || self.subscriptions.len() >= MAX_SUBSCRIPTIONS
            || self
                .subscriptions
                .iter()
                .any(|s| s.scope.peer == peer && s.scope.direction == direction)
        {
            return None;
        }
        let scope = Scope {
            peer,
            direction,
            user_session,
            generation: NotificationCounter(self.generation.checked_add(1)?),
        };
        let access = self.access_for(scope)?;
        self.generation = scope.generation.0;
        let cancel = CancellationToken::new();
        let wake = Arc::new(Notify::new());
        self.subscriptions.push(Subscription {
            scope,
            epoch: None,
            revalidate: None,
            active: false,
            visible: BTreeSet::new(),
            slot,
            transport: None,
            replacement: None,
            pending: VecDeque::new(),
            wake: wake.clone(),
            cancel: cancel.clone(),
            #[cfg(feature = "miocube-test-hooks")]
            hold_reconnect: None,
            #[cfg(feature = "miocube-test-hooks")]
            hold_write: None,
        });
        self.step(Input::Open { scope, access });
        (!cancel.is_cancelled()).then_some(Flow {
            scope,
            cancel,
            wake,
        })
    }

    fn step(&mut self, input: Input) {
        let now = self.clock.now_ms();
        let mut failed = Vec::new();
        let mut bridge_lost = false;
        for effect in self.core.step(now, input) {
            match effect {
                NotificationEffect::Send { scope, frame } => {
                    let Some(carrier) = self.core.write_carrier(scope) else {
                        continue;
                    };
                    let Some(sub) = self.find(scope) else {
                        continue;
                    };
                    if let Ok(bytes) = frame.encode()
                        && sub.pending.len() < 64
                    {
                        match frame {
                            WireFrame::Accepted { epoch, .. } => {
                                sub.epoch = Some(epoch);
                                sub.active = true;
                            }
                            WireFrame::Revalidate {
                                nonce, generation, ..
                            } => sub.revalidate = Some((nonce, generation)),
                            WireFrame::LiveSet { .. } => sub.active = true,
                            _ => {}
                        }
                        sub.pending.push_back((carrier, bytes.into()));
                        sub.wake.notify_one();
                    } else {
                        failed.push(scope);
                    }
                }
                NotificationEffect::Host { scope, mut command } => {
                    let popup_ready = self.status.popup == Capability::Ready;
                    let Some(sub) = self.find(scope) else {
                        continue;
                    };
                    match &mut command {
                        NotificationHostCommand::Show { item, popup, .. } => {
                            *popup &= popup_ready;
                            sub.visible.insert(item.card.item_id);
                        }
                        NotificationHostCommand::Hide { item_id, .. } => {
                            sub.visible.remove(item_id);
                        }
                        _ => {}
                    }
                    // Always leave room for every active receiver's ClearScope.
                    if let Some(bridge) = &self.bridge
                        && (bridge.outgoing.capacity() <= MAX_SUBSCRIPTIONS
                            || bridge.outgoing.try_send(command).is_err())
                    {
                        failed.push(scope);
                    }
                }
                NotificationEffect::CancelScope { scope } => {
                    self.subscriptions.retain(|s| s.scope != scope);
                    if let Some(p) = self
                        .preferences
                        .iter_mut()
                        .find(|p| p.peer == scope.peer && p.direction == scope.direction)
                    {
                        p.retry_at = Instant::now() + Duration::from_secs(1);
                    }
                }
                NotificationEffect::ClearScope { scope, epoch } => {
                    if let Some(sub) = self.find(scope) {
                        sub.visible.clear();
                        sub.pending.clear();
                        sub.active = false;
                        sub.revalidate = None;
                    }
                    if scope.direction == Direction::Receive
                        && let Some(epoch) = epoch
                        && let Some(bridge) = &self.bridge
                    {
                        bridge_lost |= bridge
                            .outgoing
                            .try_send(NotificationHostCommand::ClearScope {
                                user_session: scope.user_session,
                                origin_device_id: scope.peer,
                                epoch,
                            })
                            .is_err();
                    }
                }
            }
        }
        // Repeated interruptions can exhaust even the reserved clear slots.
        // Close the private feed: its EOF retires all copies for this session.
        if bridge_lost && let Some(bridge) = self.bridge.take() {
            self.preferences.clear();
            self.step(Input::Suspend {
                user_session: bridge.user_session,
                reason: Suspension::Detached,
            });
            self.sync.notify_one();
            return;
        }
        for scope in failed {
            if self.find(scope).is_some() {
                self.step(Input::Revoke { scope });
            }
        }
    }

    // Drain a bounded snapshot before a carrier transition too: an offline Post
    // must not become a fresh live event just because the next tick is later.
    fn drain_events(&mut self) {
        for _ in 0..BRIDGE_CAPACITY {
            let Some(bridge) = &mut self.bridge else {
                return;
            };
            if bridge.outgoing.is_closed() || bridge.incoming.is_closed() {
                self.suspend(Suspension::Detached);
                return;
            }
            let Ok(event) = bridge.incoming.try_recv() else {
                return;
            };
            let current = bridge.user_session;
            use NotificationHostEvent::*;
            match event {
                Ready { user_session } if user_session == current => {
                    self.step(Input::Activate { user_session });
                }
                Lost { user_session } if user_session == current => {
                    self.suspend(Suspension::Detached)
                }
                Preferences {
                    user_session,
                    peer,
                    direction,
                    preferences,
                } if user_session == current => {
                    self.set_preferences(peer, direction, preferences);
                }
                Post { user_session, post } if user_session == current => {
                    self.step(Input::LocalPost { user_session, post });
                }
                Remove {
                    user_session,
                    lifetime,
                } if user_session == current => {
                    self.step(Input::LocalRemove {
                        user_session,
                        lifetime,
                    });
                }
                Intent {
                    user_session,
                    origin_device_id,
                    epoch,
                    item_id,
                    revision,
                    intent,
                } if user_session == current => {
                    if let Some(scope) = self
                        .subscriptions
                        .iter()
                        .find(|s| {
                            s.scope.direction == Direction::Receive
                                && s.scope.peer == origin_device_id
                                && s.epoch == Some(epoch)
                        })
                        .map(|s| s.scope)
                    {
                        let stream_permitted = self.stream_permitted(origin_device_id);
                        self.step(Input::LocalIntent {
                            scope,
                            epoch,
                            item_id,
                            revision,
                            intent,
                            stream_permitted,
                        });
                    }
                }
                CheckInvocation {
                    user_session,
                    invocation,
                } if user_session == current => {
                    // Reserve clear slots even when checks pile up. A lost
                    // response cannot be retried as another OS invocation.
                    let decision = self.check_invocation(user_session, invocation);
                    let command = NotificationHostCommand::InvocationChecked {
                        user_session,
                        invocation,
                        decision,
                    };
                    if let Some(bridge) = &self.bridge
                        && (bridge.outgoing.capacity() <= MAX_SUBSCRIPTIONS
                            || bridge.outgoing.try_send(command).is_err())
                    {
                        self.suspend(Suspension::Detached);
                        return;
                    }
                }
                Outcome {
                    user_session,
                    epoch,
                    request_id,
                    outcome,
                } if user_session == current => {
                    if let Some(scope) = self
                        .subscriptions
                        .iter()
                        .find(|s| s.scope.direction == Direction::Provide && s.epoch == Some(epoch))
                        .map(|s| s.scope)
                    {
                        self.step(Input::ActionOutcome {
                            scope,
                            epoch,
                            request_id,
                            outcome,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn set_preferences(
        &mut self,
        peer: NodeId,
        direction: Direction,
        value: NotificationPreferencesDto,
    ) {
        let existing = self
            .preferences
            .iter()
            .position(|p| p.peer == peer && p.direction == direction);
        if let Some(index) = existing {
            if self.preferences[index].value == value {
                return;
            }
            self.preferences.swap_remove(index);
        }
        if let Some(scope) = self
            .subscriptions
            .iter()
            .map(|s| s.scope)
            .find(|s| s.peer == peer && s.direction == direction)
        {
            self.step(Input::Revoke { scope });
        }
        // Reject oversize private lists before retaining them, never truncate
        // a deny list or silently revert to unrestricted sharing.
        if !value.enabled || !bounded_preferences(&value) {
            return;
        }
        if self.preferences.len() >= MAX_SUBSCRIPTIONS * 2 {
            self.suspend(Suspension::Detached);
            return;
        }
        self.preferences.push(Preference {
            peer,
            direction,
            value,
            retry_at: Instant::now(),
        });
    }

    fn stream_permitted(&self, origin: NodeId) -> bool {
        let Ok(peer) = VerifyingKey::from_bytes(origin.as_bytes()) else {
            return false;
        };
        let service = Service::DesktopStream;
        self.access.member(peer)
            && self.access.member(self.access.local)
            && self
                .access
                .current_declaration(peer, service)
                .is_some_and(|d| d.capable && d.enabled)
            && self
                .access
                .ledger
                .rule(peer, service)
                .rule
                .allows_member(self.access.local)
    }

    fn peer_frame(&mut self, scope: Scope, frame: WireFrame) {
        self.drain_events();
        let Some(sub) = self.find(scope) else { return };
        match &frame {
            WireFrame::Accepted { epoch, .. } if sub.epoch.is_none() => {
                sub.epoch = Some(*epoch);
                sub.active = true;
            }
            WireFrame::LiveSet {
                nonce,
                epoch,
                generation,
                ..
            } if sub.revalidate == Some((*nonce, *generation)) && sub.epoch == Some(*epoch) => {
                sub.revalidate = None;
                sub.active = true;
            }
            _ => {}
        }
        self.step(Input::PeerFrame { scope, frame });
    }
}

// Only a logical subscription owns the driver. Connection handlers may go
// away between attempts without dropping the channel's byte progress.
enum Endpoint {
    Consumer(Arc<ResourceEndpoint>),
    Provider(
        ServiceTransport,
        Box<BoundChannel>,
        mpsc::Receiver<Replacement>,
    ),
}

struct Flow {
    scope: Scope,
    cancel: CancellationToken,
    wake: Arc<Notify>,
}

impl NotificationRuntime {
    pub(crate) async fn receive(&self, transport: ServiceTransport) {
        let Ok(Some(mut pair)) = transport.take_channel() else {
            return;
        };
        let Ok(Ok(open)) = tokio::time::timeout(
            OPEN_TIMEOUT,
            pair.control.read_control::<NotificationsOpen>(),
        )
        .await
        else {
            transport.abort(END_CHANNEL, b"");
            return;
        };
        let peer = NodeId::from_bytes(*transport.remote_id().as_bytes());
        let request = &open.channel;
        let refusal = if !open.is_supported() || pair.attempt.matches(request).is_err() {
            ChannelReady::Rejected
        } else if request.resume {
            let mut gate = self.gate.lock().unwrap();
            gate.drain_events();
            let reservation = gate
                .subscriptions
                .iter()
                .find(|sub| sub.scope.peer == peer && sub.scope.direction == Direction::Provide)
                .map(|sub| sub.scope)
                .filter(|scope| gate.authorized(*scope))
                .and_then(|scope| gate.find(scope))
                .ok_or(ChannelReady::Ended)
                .and_then(|sub| {
                    let slot = sub.slot.as_mut().ok_or(ChannelReady::Ended)?;
                    let refusal = sub.replacement.is_some().then_some(ChannelReady::Busy);
                    let permit = slot.reserve(request, refusal).map_err(|e| e.into_ready())?;
                    sub.replacement = Some(transport.clone());
                    Ok(permit)
                });
            match reservation {
                Ok(permit) => {
                    permit.send((transport, pair, request.generation));
                    return;
                }
                Err(ready) => ready,
            }
        } else {
            match pair.open_slot(request) {
                Ok((slot, replacements)) => {
                    let mut gate = self.gate.lock().unwrap();
                    gate.drain_events();
                    if let Some(flow) = gate.open(peer, Direction::Provide, Some(slot)) {
                        gate.find(flow.scope).unwrap().transport = Some(transport.clone());
                        self.spawn(
                            flow,
                            Endpoint::Provider(transport, Box::new(pair), replacements),
                        );
                        return;
                    }
                    ChannelReady::Rejected
                }
                Err(ready) => ready,
            }
        };
        let _ = pair.finish_open(refusal).await;
    }

    fn spawn(&self, flow: Flow, endpoint: Endpoint) {
        let gate = self.gate.clone();
        let budget = self.budget.clone();
        self.tasks.spawn(async move {
            let channel = Arc::new(BusinessChannel::new(budget, ChannelClass::Notifications));
            let (writer, reader) = BusinessChannel::direct_io(channel.clone());
            let network = async {
                match endpoint {
                    Endpoint::Provider(transport, pair, replacements) => {
                        flow.provide(&gate, &channel, transport, *pair, replacements)
                            .await
                    }
                    Endpoint::Consumer(resources) => {
                        flow.subscribe(&gate, &channel, &resources).await
                    }
                }
            };
            tokio::select! {
                biased;
                _ = flow.cancel.cancelled() => {}
                _ = channel.run_direct(network) => {}
                _ = flow.read(&gate, reader) => {}
                _ = flow.write(&gate, writer) => {}
            }
            gate.lock()
                .unwrap()
                .step(Input::Revoke { scope: flow.scope });
        });
    }
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

impl Flow {
    fn bind(&self, gate: &Mutex<Gate>, transport: &ServiceTransport) -> io::Result<()> {
        let mut gate = gate.lock().unwrap();
        if transport.remote_id().as_bytes() != self.scope.peer.as_bytes()
            || !transport.is_member()
            || !gate.authorized(self.scope)
        {
            transport.abort(END_CHANNEL, b"");
            return Err(denied());
        }
        let sub = gate.find(self.scope).unwrap();
        sub.replacement = None;
        sub.transport = Some(transport.clone());
        Ok(())
    }

    fn interrupted(&self, gate: &Mutex<Gate>) -> io::Result<()> {
        let mut gate = gate.lock().unwrap();
        gate.step(Input::Interrupted { scope: self.scope });
        gate.find(self.scope).ok_or_else(denied)?.transport = None;
        Ok(())
    }

    fn before_data(&self, gate: &Mutex<Gate>, generation: u64) -> io::Result<()> {
        let mut gate = gate.lock().unwrap();
        gate.drain_events();
        if !gate.authorized(self.scope) {
            return Err(denied());
        }
        if generation > 0 {
            gate.step(Input::Reconnected {
                scope: self.scope,
                generation: NotificationCounter(generation),
            });
        }
        if self.cancel.is_cancelled() {
            return Err(denied());
        }
        Ok(())
    }

    async fn provide(
        &self,
        gate: &Mutex<Gate>,
        channel: &BusinessChannel,
        mut transport: ServiceTransport,
        mut pair: BoundChannel,
        mut incoming: mpsc::Receiver<Replacement>,
    ) -> Result<(), ChannelFailure> {
        let mut generation = 0;
        loop {
            let check = async {
                self.before_data(gate, generation)
                    .map_err(ChannelError::Business)
            };
            match channel.accept_carrier(pair, &transport, check).await {
                Err(ChannelError::NetworkInterrupted) => self.interrupted(gate)?,
                Err(ChannelError::Business(error)) => return Err(error.into()),
                Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
                Ok(()) => return Ok(()),
            }
            let deadline = channel.begin_recovery();
            (transport, pair, generation) = tokio::time::timeout_at(deadline, incoming.recv())
                .await
                .map_err(|_| RecoveryExpired)?
                .ok_or_else(denied)?;
            if tokio::time::Instant::now() >= deadline {
                return Err(RecoveryExpired.into());
            }
            self.bind(gate, &transport)?;
        }
    }

    async fn subscribe(
        &self,
        gate: &Mutex<Gate>,
        channel: &BusinessChannel,
        resources: &ResourceEndpoint,
    ) -> Result<(), ChannelFailure> {
        let peer = EndpointId::from_bytes(self.scope.peer.as_bytes()).map_err(|_| denied())?;
        let contact = resources
            .dial_service(EndpointAddr::new(peer), SERVICE)
            .await?;
        let first = tokio::time::timeout(OPEN_TIMEOUT, contact.channel(SERVICE, None)).await??;
        drop(contact);
        self.bind(gate, &first.0)?;
        channel
            .carry_with_recovery(
                first,
                |stream, request, deadline| async move {
                    let generation = request.generation;
                    let deadline =
                        deadline.or_else(|| Some(tokio::time::Instant::now() + OPEN_TIMEOUT));
                    let stream = stream
                        .open_notifications(&NotificationsOpen::new(request), deadline)
                        .await?;
                    self.before_data(gate, generation)?;
                    Ok(stream)
                },
                |deadline, previous| async move {
                    self.interrupted(gate)?;
                    #[cfg(feature = "miocube-test-hooks")]
                    {
                        let hold = gate
                            .lock()
                            .unwrap()
                            .find(self.scope)
                            .and_then(|s| s.hold_reconnect.take());
                        if let Some(hold) = hold {
                            hold.cancelled().await;
                        }
                    }
                    let next = resources
                        .reconnect_channel(EndpointAddr::new(peer), SERVICE, deadline, &previous)
                        .await?;
                    self.bind(gate, &next.0)?;
                    Ok(next)
                },
            )
            .await
    }

    #[cfg(feature = "miocube-test-hooks")]
    async fn pause_write(&self, gate: &Mutex<Gate>, started: bool) {
        let hold = gate
            .lock()
            .unwrap()
            .find(self.scope)
            .and_then(|sub| sub.hold_write.take_if(|hold| hold.0 == started));
        if let Some((_, reached, release)) = hold {
            reached.cancel();
            release.cancelled().await;
        }
    }

    async fn write(&self, gate: &Mutex<Gate>, mut writer: ChannelWriter) -> io::Result<()> {
        loop {
            let frame = gate
                .lock()
                .unwrap()
                .find(self.scope)
                .ok_or_else(denied)?
                .pending
                .pop_front();
            if let Some((carrier, bytes)) = frame {
                #[cfg(feature = "miocube-test-hooks")]
                self.pause_write(gate, false).await;
                if !gate.lock().unwrap().core.begin_write(self.scope, carrier) {
                    continue;
                }
                #[cfg(feature = "miocube-test-hooks")]
                self.pause_write(gate, true).await;
                writer.write_bytes(bytes).await?;
                if !gate.lock().unwrap().core.finish_write(self.scope, carrier) {
                    return Err(denied());
                }
            } else {
                self.wake.notified().await;
            }
        }
    }

    async fn read(&self, gate: &Mutex<Gate>, mut reader: ChannelReader) -> io::Result<()> {
        loop {
            let mut prefix = [0; 4];
            read_exact(&mut reader, &mut prefix).await?;
            let n = frame_length(prefix).map_err(|_| io::ErrorKind::InvalidData)?;
            let mut bytes = vec![0; n + 4];
            bytes[..4].copy_from_slice(&prefix);
            read_exact(&mut reader, &mut bytes[4..]).await?;
            let frame = WireFrame::decode(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
            gate.lock().unwrap().peer_frame(self.scope, frame);
            if self.cancel.is_cancelled() {
                return Ok(());
            }
        }
    }
}

async fn read_exact(reader: &mut ChannelReader, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = reader.read(buf).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(feature = "miocube-test-hooks")]
impl NativeNotifications {
    /// Pause the next dequeued receiver frame before or after begin_write.
    /// Wait for the first token, then cancel the second to resume the writer.
    /// The third is cancelled only when this logical subscription retires.
    #[doc(hidden)]
    pub fn test_pause_notification_write(
        &self,
        peer: NodeId,
        started: bool,
    ) -> Option<(CancellationToken, CancellationToken, CancellationToken)> {
        let runtime = self.runtime()?;
        let mut gate = runtime.gate.lock().unwrap();
        let sub = gate.subscriptions.iter_mut().find(|s| {
            s.scope.peer == peer && s.scope.direction == Direction::Receive && s.active
        })?;
        let reached = CancellationToken::new();
        let release = CancellationToken::new();
        sub.hold_write = Some((started, reached.clone(), release.clone()));
        Some((reached, release, sub.cancel.child_token()))
    }

    /// Interrupt only this paired carrier and hold the next dial at the real
    /// recovery boundary until the fixture releases it.
    #[doc(hidden)]
    pub fn test_interrupt_receive(&self, peer: NodeId) -> Option<CancellationToken> {
        let runtime = self.runtime()?;
        let mut gate = runtime.gate.lock().unwrap();
        let sub = gate.subscriptions.iter_mut().find(|s| {
            s.scope.peer == peer && s.scope.direction == Direction::Receive && s.active
        })?;
        let release = CancellationToken::new();
        sub.hold_reconnect = Some(release.clone());
        sub.transport
            .as_ref()?
            .abort(crate::channel_stream::REPLACE_CARRIER, b"");
        Some(release)
    }
}

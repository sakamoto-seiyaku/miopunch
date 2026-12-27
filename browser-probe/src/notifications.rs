//! Private, receive-only adapter. The shared reducer owns lifetimes, actions,
//! replay protection, leases and recovery. No field here belongs to SavedNode.
use miocube_core::notifications::{Direction, NotificationScope, WireError, frame_length};
use miocube_types::{NodeId, notifications::*};

fn receive_scope(peer: NodeId, session: u64, generation: u64) -> NotificationScope {
    NotificationScope {
        peer,
        direction: Direction::Receive,
        user_session: NotificationCounter(session),
        generation: NotificationCounter(generation),
    }
}

fn receive_preferences(json: &str) -> Option<NotificationPreferencesDto> {
    let prefs: NotificationPreferencesDto = serde_json::from_str(json).ok()?;
    // The provider owns App selectors. Never accept a filter that this end
    // can't enforce (the protocol deliberately omits application IDs).
    (prefs.app_allowlist.is_none() && prefs.app_blocklist.is_empty()).then_some(prefs)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    origin_device_id: NodeId,
    epoch: NotificationId,
    item_id: NotificationId,
    revision: NotificationCounter,
    intent: NotificationIntent,
}

fn frame_buffer(prefix: [u8; 4]) -> Result<Vec<u8>, WireError> {
    let len = frame_length(prefix)?;
    let mut buffer = vec![0; 4 + len];
    buffer[..4].copy_from_slice(&prefix);
    Ok(buffer)
}

fn clear(scope: NotificationScope, epoch: NotificationId) -> NotificationHostCommand {
    NotificationHostCommand::ClearScope {
        user_session: scope.user_session,
        origin_device_id: scope.peer,
        epoch,
    }
}

// Do not expose even the private feed's keys to system notification history.
// The epoch changes on every new subscription; revision is not part of a tag.
fn popup_tag(origin: NodeId, epoch: NotificationId, item: NotificationId) -> String {
    let mut tag = blake3::Hasher::new();
    tag.update(origin.as_bytes())
        .update(&epoch.0)
        .update(&item.0);
    hex::encode(&tag.finalize().as_bytes()[..16])
}

#[cfg(target_arch = "wasm32")]
pub use runtime::BrowserNotifications;
#[cfg(target_arch = "wasm32")]
pub(crate) use runtime::{Link, NodeCounters, Runtime, Subscription};

mod runtime {
    use super::*;
    #[cfg(target_arch = "wasm32")]
    use crate::error;
    #[cfg(target_arch = "wasm32")]
    use miocube_core::business_channel::{BusinessChannel, ChannelReader};
    use miocube_core::{
        business_channel::ChannelFailure,
        notifications::{
            MAX_SUBSCRIPTIONS, NotificationEffect as Effect, NotificationInput as Input,
            NotificationLeaseClock, NotificationPreferenceUpdate, NotificationSync, Suspension,
            WireFrame, notification_preference_update,
        },
        service_policy::{Service, ServiceAccess, now},
    };
    #[cfg(target_arch = "wasm32")]
    use miocube_types::NetworkId;
    #[cfg(target_arch = "wasm32")]
    use n0_future::time::{Instant, sleep};
    use p2panda_core::VerifyingKey;
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        rc::Rc,
        sync::Arc,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use wasm_bindgen::prelude::*;

    #[cfg(not(target_arch = "wasm32"))]
    fn error(_: impl std::fmt::Display) -> JsValue {
        JsValue::NULL
    }

    #[cfg(target_arch = "wasm32")]
    fn page_secret() -> Result<[u8; 32], JsValue> {
        let crypto = js_sys::Reflect::get(&js_sys::global(), &"crypto".into())?;
        let random = js_sys::Reflect::get(&crypto, &"getRandomValues".into())?
            .dyn_into::<js_sys::Function>()?;
        let bytes = js_sys::Uint8Array::new_with_length(32);
        random.call1(&crypto, &bytes)?;
        let mut secret = [0; 32];
        bytes.copy_to(&mut secret);
        Ok(secret)
    }

    fn denied() -> JsValue {
        error("notification subscription unavailable")
    }

    const FIRST_RETRY_MS: u64 = 1_000;
    const MAX_RETRY_MS: u64 = 30_000;

    // Policy covers the gaps between routes too. Each route owns only a
    // child token, so a failed stream cannot revoke the user's opt-in.
    struct Preference {
        value: NotificationPreferencesDto,
        scope: NotificationScope,
        policy: CancellationToken,
        retry_at: Option<u64>,
        delay_ms: u64,
    }

    impl Drop for Preference {
        fn drop(&mut self) {
            self.policy.cancel();
        }
    }

    struct Route {
        scope: NotificationScope,
        cancel: CancellationToken,
        outgoing: mpsc::Sender<(NotificationCounter, Vec<u8>)>,
        epoch: Option<NotificationId>,
        accepted: bool,
    }

    // Kept by BrowserServices even if the private UI handle is replaced.
    #[derive(Default)]
    pub(crate) struct NodeCounters {
        session: Cell<u64>,
        generation: Cell<u64>,
    }

    pub(crate) struct Runtime {
        sync: RefCell<NotificationSync>,
        #[cfg(target_arch = "wasm32")]
        callback: js_sys::Function,
        #[cfg(not(target_arch = "wasm32"))]
        commands: RefCell<Vec<NotificationHostCommand>>,
        access: Box<dyn Fn() -> Option<Arc<ServiceAccess>>>,
        start: Box<dyn Fn(Subscription) -> Result<(), JsValue>>,
        counters: Rc<NodeCounters>,
        active: Cell<bool>,
        ticking: Cell<bool>,
        detached: Cell<bool>,
        preferences: RefCell<BTreeMap<NodeId, Preference>>,
        routes: RefCell<BTreeMap<NodeId, Route>>,
        #[cfg(target_arch = "wasm32")]
        started: Instant,
        lease_clock: RefCell<NotificationLeaseClock>,
        #[cfg(not(target_arch = "wasm32"))]
        clock: Cell<u64>,
        #[cfg(not(target_arch = "wasm32"))]
        wall: Cell<u64>,
    }

    impl Runtime {
        #[cfg(target_arch = "wasm32")]
        pub(crate) fn new(
            network: NetworkId,
            local: NodeId,
            counters: Rc<NodeCounters>,
            callback: js_sys::Function,
            access: impl Fn() -> Option<Arc<ServiceAccess>> + 'static,
            start: impl Fn(Subscription) -> Result<(), JsValue> + 'static,
        ) -> Result<Rc<Self>, JsValue> {
            Ok(Rc::new(Self {
                sync: RefCell::new(NotificationSync::new(network, local, page_secret()?)),
                callback,
                access: Box::new(access),
                start: Box::new(start),
                counters,
                active: Cell::new(false),
                ticking: Cell::new(false),
                detached: Cell::new(false),
                preferences: RefCell::default(),
                routes: RefCell::default(),
                started: Instant::now(),
                lease_clock: RefCell::new(NotificationLeaseClock::new(
                    0,
                    js_sys::Date::now() as u64,
                )),
            }))
        }

        // A wall-clock correction must not extend or bypass retry backoff.
        fn monotonic_ms(&self) -> u64 {
            #[cfg(target_arch = "wasm32")]
            {
                self.started.elapsed().as_millis() as u64
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.clock.get()
            }
        }

        // All callers run on the page executor. No await or external UI
        // listener inside a step. A blocked data sink never blocks revocation.
        fn step(&self, input: Input) {
            #[cfg(target_arch = "wasm32")]
            let wall = js_sys::Date::now() as u64;
            #[cfg(not(target_arch = "wasm32"))]
            let wall = self.wall.get();
            let elapsed = self
                .lease_clock
                .borrow_mut()
                .sample(self.monotonic_ms(), wall);
            let effects = self.sync.borrow_mut().step(elapsed, input);
            let mut failed = Vec::new();
            'effects: for effect in effects {
                match effect {
                    Effect::Send { scope, frame } => {
                        let Some(carrier) = self.sync.borrow().write_carrier(scope) else {
                            continue;
                        };
                        let routes = self.routes.borrow();
                        let Some(route) = routes.get(&scope.peer).filter(|r| r.scope == scope)
                        else {
                            continue;
                        };
                        if route.cancel.is_cancelled()
                            || !frame.encode().is_ok_and(|bytes| {
                                route.outgoing.try_send((carrier, bytes)).is_ok()
                            })
                        {
                            route.cancel.cancel();
                            failed.push(scope);
                        }
                    }
                    Effect::Host { scope, command } => {
                        if matches!(
                            command,
                            NotificationHostCommand::Show { .. }
                                | NotificationHostCommand::Navigate { .. }
                        ) && !self.route_is_live(scope)
                        {
                            continue;
                        }
                        if !self.emit(&command) {
                            failed.push(scope);
                        }
                    }
                    Effect::ReplaceScopeDrawer { scope, items, .. } => {
                        // The page already received ClearScope at interruption.
                        // Keep its command callback contract and restore silently.
                        for item in items {
                            if !self.route_is_live(scope) {
                                continue 'effects;
                            }
                            if !self.emit(&NotificationHostCommand::Show {
                                user_session: scope.user_session,
                                item,
                                popup: false,
                                sound_enabled: false,
                            }) {
                                failed.push(scope);
                                continue 'effects;
                            }
                        }
                        self.mark_accepted(scope);
                    }
                    Effect::CancelScope { scope } => {
                        let mut routes = self.routes.borrow_mut();
                        if routes.get(&scope.peer).is_some_and(|r| r.scope == scope) {
                            routes.remove(&scope.peer).unwrap().cancel.cancel();
                            if self.active.get()
                                && let Some(pref) =
                                    self.preferences.borrow_mut().get_mut(&scope.peer)
                                && pref.scope == scope
                                && !pref.policy.is_cancelled()
                            {
                                pref.retry_at =
                                    Some(self.monotonic_ms().saturating_add(pref.delay_ms));
                                pref.delay_ms = (pref.delay_ms * 2).min(MAX_RETRY_MS);
                            }
                        }
                    }
                    Effect::ClearScope { scope, epoch } => {
                        if let Some(epoch) = epoch {
                            self.emit(&clear(scope, epoch));
                        }
                        self.changed();
                    }
                }
            }
            for scope in failed {
                self.revoke(scope);
            }
        }

        fn route_is_live(&self, scope: NotificationScope) -> bool {
            self.routes
                .borrow()
                .get(&scope.peer)
                .is_some_and(|route| route.scope == scope && !route.cancel.is_cancelled())
        }

        fn mark_accepted(&self, scope: NotificationScope) {
            {
                let mut routes = self.routes.borrow_mut();
                let Some(route) = routes
                    .get_mut(&scope.peer)
                    .filter(|r| r.scope == scope && !r.cancel.is_cancelled())
                else {
                    return;
                };
                route.accepted = true;
            }
            if let Some(pref) = self.preferences.borrow_mut().get_mut(&scope.peer)
                && pref.scope == scope
            {
                pref.delay_ms = FIRST_RETRY_MS;
            }
            self.changed();
        }

        #[cfg(not(target_arch = "wasm32"))]
        fn emit(&self, command: &NotificationHostCommand) -> bool {
            self.commands.borrow_mut().push(command.clone());
            true
        }

        #[cfg(target_arch = "wasm32")]
        fn emit(&self, command: &NotificationHostCommand) -> bool {
            serde_json::to_string(command).is_ok_and(|json| {
                let tag = match command {
                    NotificationHostCommand::Show {
                        item, popup: true, ..
                    } => JsValue::from_str(&popup_tag(
                        item.origin_device_id,
                        item.epoch,
                        item.card.item_id,
                    )),
                    _ => JsValue::UNDEFINED,
                };
                self.callback
                    .call2(&JsValue::UNDEFINED, &json.into(), &tag)
                    .is_ok()
            })
        }

        // A null command invalidates capability/count views only.
        fn changed(&self) {
            #[cfg(target_arch = "wasm32")]
            let _ = self.callback.call1(&JsValue::UNDEFINED, &JsValue::NULL);
        }

        fn revoke(&self, scope: NotificationScope) {
            if self
                .routes
                .borrow()
                .get(&scope.peer)
                .is_some_and(|r| r.scope == scope)
            {
                self.step(Input::Revoke { scope });
            }
        }

        pub(crate) fn enforce_access(&self) {
            if self.detached.get() {
                return;
            }
            let Some(access) = (self.access)() else {
                self.detach();
                return;
            };
            let revoked: Vec<_> = self
                .preferences
                .borrow()
                .values()
                .filter(|p| {
                    p.policy.is_cancelled()
                        || access
                            .notification_access(p.scope, Some(&p.value))
                            .is_none()
                })
                .map(|p| p.scope)
                .collect();
            for scope in revoked {
                self.preferences.borrow_mut().remove(&scope.peer);
                if self.routes.borrow().contains_key(&scope.peer) {
                    self.revoke(scope);
                } else {
                    // No ClearScope effect when revocation lands during backoff.
                    self.changed();
                }
            }
        }

        fn open(
            self: &Rc<Self>,
            peer: NodeId,
            preferences: NotificationPreferencesDto,
        ) -> Result<(), JsValue> {
            if !self.active.get()
                || self.routes.borrow().contains_key(&peer)
                || self.routes.borrow().len() >= MAX_SUBSCRIPTIONS
            {
                return Err(denied());
            }
            let generation = self
                .counters
                .generation
                .get()
                .checked_add(1)
                .ok_or_else(denied)?;
            let scope = receive_scope(peer, self.counters.session.get(), generation);
            let access = (self.access)()
                .and_then(|a| a.notification_access(scope, Some(&preferences)))
                .ok_or_else(denied)?;
            self.counters.generation.set(generation);
            let existing = self
                .preferences
                .borrow()
                .get(&peer)
                .map(|p| p.policy.clone());
            let watch = existing.is_none();
            let policy = existing.unwrap_or_default();
            let cancel = policy.child_token();
            let (sender, outgoing) = mpsc::channel(2);
            self.routes.borrow_mut().insert(
                peer,
                Route {
                    scope,
                    cancel: cancel.clone(),
                    outgoing: sender,
                    epoch: None,
                    accepted: false,
                },
            );
            self.step(Input::Open { scope, access });
            let link = Link {
                runtime: self.clone(),
                scope,
                cancel,
                opened: Cell::new(false),
            };
            if !link.permitted()
                || (self.start)(Subscription {
                    link,
                    outgoing,
                    watch: watch.then(|| policy.clone()),
                })
                .is_err()
            {
                self.revoke(scope);
                return Err(denied());
            }
            self.preferences
                .borrow_mut()
                .entry(peer)
                .and_modify(|p| {
                    p.scope = scope;
                    p.retry_at = None;
                })
                .or_insert_with(|| Preference {
                    value: preferences,
                    scope,
                    policy,
                    retry_at: None,
                    delay_ms: FIRST_RETRY_MS,
                });
            self.start_clock();
            Ok(())
        }

        // Keep the node clock alive through a gap with no remaining route.
        fn start_clock(self: &Rc<Self>) {
            if self.ticking.replace(true) {
                return;
            }
            #[cfg(target_arch = "wasm32")]
            {
                let weak = Rc::downgrade(self);
                let session = self.counters.session.get();
                wasm_bindgen_futures::spawn_local(async move {
                    loop {
                        sleep(std::time::Duration::from_millis(50)).await;
                        let Some(runtime) = weak.upgrade() else { break };
                        if !runtime.clock_tick(session) {
                            break;
                        }
                    }
                });
            }
        }

        fn clock_tick(self: &Rc<Self>, session: u64) -> bool {
            if !self.active.get() || self.counters.session.get() != session {
                return false;
            }
            self.tick();
            if !self.active.get() || self.preferences.borrow().is_empty() {
                self.ticking.set(false);
                return false;
            }
            self.reconcile();
            true
        }

        fn suspend(&self, reason: Suspension) {
            if self.active.replace(false) {
                self.ticking.set(false);
                for pref in self.preferences.borrow_mut().values_mut() {
                    pref.retry_at = None;
                    pref.delay_ms = FIRST_RETRY_MS;
                }
            }
            // A real retirement must also discard a visibility pause's
            // retained budget when there is no longer an active generation.
            self.step(Input::Suspend {
                user_session: NotificationCounter(self.counters.session.get()),
                reason,
            });
        }

        pub(crate) fn detach(&self) {
            if !self.detached.replace(true) {
                self.preferences.borrow_mut().clear();
                self.suspend(Suspension::Detached);
                self.changed();
            }
        }

        fn tick(&self) {
            self.enforce_access();
            if self.active.get() {
                self.step(Input::Tick);
            }
        }

        fn reconcile(self: &Rc<Self>) {
            let now = self.monotonic_ms();
            let due: Vec<_> = self
                .preferences
                .borrow()
                .values()
                .filter(|p| {
                    p.scope.user_session.0 == self.counters.session.get()
                        && p.retry_at.is_some_and(|at| at <= now)
                })
                .map(|p| (p.scope.peer, p.value.clone()))
                .collect();
            for (peer, prefs) in due {
                // Transport failures arrive asynchronously via Link::ended.
                // A synchronous refusal means this scope cannot be opened.
                if self.open(peer, prefs).is_err() {
                    self.preferences.borrow_mut().remove(&peer);
                    self.changed();
                }
            }
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
    pub struct BrowserNotifications(pub(crate) Rc<Runtime>);

    impl Drop for BrowserNotifications {
        fn drop(&mut self) {
            self.0.detach();
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
    impl BrowserNotifications {
        /// Check at consumption, even if a command was queued while visible.
        pub fn user_session(&self) -> Option<String> {
            (self.0.active.get() && !self.0.detached.get())
                .then(|| self.0.counters.session.get().to_string())
        }

        pub fn activate(&self) -> Result<String, JsValue> {
            let runtime = &self.0;
            runtime.enforce_access();
            if runtime.detached.get() {
                return Err(denied());
            }
            if runtime.active.get() {
                return Ok(runtime.counters.session.get().to_string());
            }
            // The same node can reopen in this page before the UI drains its queue.
            #[cfg(target_arch = "wasm32")]
            let session = {
                thread_local! { static LAST: Cell<u64> = const { Cell::new(0) }; }
                LAST.with(|last| {
                    let next = last.get().checked_add(1).ok_or_else(denied)?;
                    last.set(next);
                    Ok::<_, JsValue>(next)
                })?
            };
            #[cfg(not(target_arch = "wasm32"))]
            let session = runtime
                .counters
                .session
                .get()
                .checked_add(1)
                .ok_or_else(denied)?;
            runtime.counters.session.set(session);
            runtime.active.set(true);
            runtime.step(Input::Activate {
                user_session: NotificationCounter(session),
            });
            // Resume the user's choices, never a previous session's deadline.
            let preferences: Vec<_> = runtime
                .preferences
                .borrow()
                .values()
                .map(|p| (p.scope.peer, p.value.clone()))
                .collect();
            for (peer, prefs) in preferences {
                if runtime.open(peer, prefs).is_err() {
                    runtime.preferences.borrow_mut().remove(&peer);
                }
            }
            Ok(session.to_string())
        }

        pub fn suspend(&self) {
            self.0.suspend(Suspension::Locked);
        }

        /// Same authorized page becoming hidden. Keep only the reducer's
        /// popup quota across the next activate; locked or retired pages
        /// must use suspend or dispose of the feed instead.
        pub fn suspend_page_hidden(&self) {
            self.0.suspend(Suspension::PageHidden);
        }

        pub fn status(&self) -> Result<String, JsValue> {
            use NotificationCapabilityState as Capability;
            self.0.tick();
            let status = NotificationHostStatus {
                enabled: !self.0.preferences.borrow().is_empty(),
                capture: Capability::Unsupported,
                receive: if self.0.detached.get() {
                    Capability::Detached
                } else if self.0.active.get() {
                    Capability::Ready
                } else {
                    Capability::Suspended
                },
                active_subscriptions: self
                    .0
                    .routes
                    .borrow()
                    .values()
                    .filter(|r| r.accepted)
                    .count() as u16,
                ..Default::default()
            };
            serde_json::to_string(&status).map_err(error)
        }

        pub fn set_preferences(&self, peer: &str, json: &str) -> Result<(), JsValue> {
            let peer = peer.parse::<NodeId>().map_err(|_| denied())?;
            let prefs = receive_preferences(json).ok_or_else(denied)?;
            let runtime = &self.0;
            let update = {
                let choices = runtime.preferences.borrow();
                notification_preference_update(
                    &prefs,
                    choices.len(),
                    choices.contains_key(&peer),
                    MAX_SUBSCRIPTIONS,
                )
            };
            if matches!(
                update,
                NotificationPreferenceUpdate::InvalidFilters(_)
                    | NotificationPreferenceUpdate::AtCapacity
            ) {
                return Err(denied());
            }
            runtime.enforce_access();
            if runtime
                .preferences
                .borrow()
                .get(&peer)
                .is_some_and(|p| p.value == prefs)
            {
                return Ok(());
            }
            let old = runtime.preferences.borrow_mut().remove(&peer);
            if let Some(old) = old {
                runtime.revoke(old.scope);
            }
            if update == NotificationPreferenceUpdate::Store {
                runtime.open(peer, prefs)?;
            }
            runtime.changed();
            Ok(())
        }

        /// Only local viewer availability is supplied by JS. Never accept a
        /// permission decision or an arbitrary host event from the drawer.
        pub fn send_intent(&self, json: &str, viewer_available: bool) -> Result<(), JsValue> {
            let input: Intent = serde_json::from_str(json).map_err(|_| denied())?;
            let peer = input.origin_device_id;
            let runtime = &self.0;
            runtime.enforce_access();
            let scope = runtime
                .routes
                .borrow()
                .get(&peer)
                .filter(|r| r.accepted && r.epoch == Some(input.epoch))
                .map(|r| r.scope)
                .ok_or_else(denied)?;
            let stream_permitted = viewer_available
                && matches!(input.intent, NotificationIntent::Click)
                && (runtime.access)().is_some_and(|a| {
                    let Ok(provider) = VerifyingKey::from_bytes(peer.as_bytes()) else {
                        return false;
                    };
                    let service = Service::DesktopStream;
                    a.ledger.allows(provider, service, a.local, &a.auth, now())
                        && a.current_declaration(provider, service)
                            .is_some_and(|d| d.capable && d.enabled)
                });
            runtime.step(Input::LocalIntent {
                scope,
                epoch: input.epoch,
                item_id: input.item_id,
                revision: input.revision,
                intent: input.intent,
                stream_permitted,
            });
            Ok(())
        }
    }

    pub(crate) struct Subscription {
        pub(crate) link: Link,
        pub(crate) watch: Option<CancellationToken>,
        pub(crate) outgoing: mpsc::Receiver<(NotificationCounter, Vec<u8>)>,
    }

    pub(crate) struct Link {
        runtime: Rc<Runtime>,
        pub(crate) scope: NotificationScope,
        pub(crate) cancel: CancellationToken,
        opened: Cell<bool>,
    }

    impl Link {
        pub(crate) fn permitted(&self) -> bool {
            !self.cancel.is_cancelled()
                && self.runtime.active.get()
                && self.scope.user_session.0 == self.runtime.counters.session.get()
                && (self.runtime.access)().is_some_and(|a| a.notification_permitted(self.scope))
        }

        pub(crate) fn ended(&self) {
            self.runtime.enforce_access();
            self.runtime.revoke(self.scope);
        }

        pub(crate) fn interrupted(&self) -> Result<(), ChannelFailure> {
            // A lost initial Ready has no active application carrier yet.
            if self.opened.get() {
                if let Some(route) = self
                    .runtime
                    .routes
                    .borrow_mut()
                    .get_mut(&self.scope.peer)
                    .filter(|route| route.scope == self.scope)
                {
                    route.accepted = false;
                }
                self.runtime.step(Input::Interrupted { scope: self.scope });
            }
            // Never finish a partially handed-off action on a new carrier.
            if !self.permitted() {
                return Err("notification carrier retired".into());
            }
            Ok(())
        }

        pub(crate) fn ready(&self, generation: u64) -> Result<(), ChannelFailure> {
            self.runtime.tick();
            if !self.permitted() {
                return Err("notification access revoked".into());
            }
            if self.opened.replace(true) {
                self.runtime.step(Input::Reconnected {
                    scope: self.scope,
                    generation: NotificationCounter(generation),
                });
            }
            if self.cancel.is_cancelled() {
                return Err("notification subscription expired".into());
            }
            Ok(())
        }

        fn receive_frame(&self, frame: WireFrame) -> bool {
            if !self.permitted() {
                return false;
            }
            // Recovery updates status only from the reducer's drawer batch.
            let accepted = {
                let mut routes = self.runtime.routes.borrow_mut();
                let Some(route) = routes
                    .get_mut(&self.scope.peer)
                    .filter(|r| r.scope == self.scope)
                else {
                    return false;
                };
                match &frame {
                    WireFrame::Accepted { epoch, .. } if route.epoch.is_none() => {
                        route.epoch = Some(*epoch);
                        true
                    }
                    _ => false,
                }
            };
            self.runtime.step(Input::PeerFrame {
                scope: self.scope,
                frame,
            });
            if self.cancel.is_cancelled() {
                return false;
            }
            if accepted {
                self.runtime.mark_accepted(self.scope);
            }
            true
        }

        #[cfg(target_arch = "wasm32")]
        pub(crate) async fn io(
            &self,
            channel: Arc<BusinessChannel>,
            mut outgoing: mpsc::Receiver<(NotificationCounter, Vec<u8>)>,
        ) -> Result<(), ChannelFailure> {
            let (mut writer, mut reader) = BusinessChannel::direct_io(channel);
            let send = async {
                while let Some((carrier, bytes)) = outgoing.recv().await {
                    if !self.permitted() {
                        break;
                    }
                    if !self
                        .runtime
                        .sync
                        .borrow_mut()
                        .begin_write(self.scope, carrier)
                    {
                        continue;
                    }
                    writer.write_bytes(bytes.into()).await?;
                    if !self
                        .runtime
                        .sync
                        .borrow_mut()
                        .finish_write(self.scope, carrier)
                    {
                        return Err("notification carrier retired".into());
                    }
                }
                Ok::<(), ChannelFailure>(())
            };
            let receive = async {
                loop {
                    let mut prefix = [0; 4];
                    read_exact(&mut reader, &mut prefix).await?;
                    let mut bytes = frame_buffer(prefix)?;
                    read_exact(&mut reader, &mut bytes[4..]).await?;
                    let frame = WireFrame::decode(&bytes)?;
                    if !self.receive_frame(frame) {
                        return Ok::<(), ChannelFailure>(());
                    }
                }
            };
            tokio::select! {
                result = send => result,
                result = receive => result,
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    async fn read_exact(
        reader: &mut ChannelReader,
        mut dst: &mut [u8],
    ) -> Result<(), ChannelFailure> {
        while !dst.is_empty() {
            let count = reader.read(dst).await?;
            if count == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            dst = &mut dst[count..];
        }
        Ok(())
    }

    // Drive the same clock, subscription owner and frame handler as the page.
    // Only the browser timer, JS callback and paired stream are replaced.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    mod recovery {
        use super::*;
        use miocube_core::{
            management_action::ManagementAction,
            management_auth::{ManagementAuth, ManagementRecord},
            service_policy::{ServiceAction, ServiceLedger, ServiceRule},
        };
        use p2panda_core::SigningKey;

        const ENABLED: &str = r#"{"enabled":true,"preview":"always"}"#;

        struct Page {
            feed: BrowserNotifications,
            peer: NodeId,
            starts: mpsc::UnboundedReceiver<Subscription>,
            access: Rc<RefCell<Arc<ServiceAccess>>>,
            denied: Arc<ServiceAccess>,
            stopped: Arc<ServiceAccess>,
        }

        impl Page {
            fn new() -> Self {
                Self::new_at(0, 0)
            }

            fn new_at(monotonic_ms: u64, wall_ms: u64) -> Self {
                let signer = SigningKey::generate();
                let provider = signer.verifying_key();
                let local = SigningKey::generate().verifying_key();
                let (anchor, create) =
                    ManagementRecord::create(&SigningKey::generate(), provider).unwrap();
                let mut auth = ManagementAuth::new(anchor);
                auth.accept(create.header()).unwrap();
                let add = ManagementRecord::author(
                    &auth,
                    &signer,
                    ManagementAction::AddMember(local),
                    None,
                )
                .unwrap();
                auth.accept(add.header()).unwrap();

                let service = Service::Notifications;
                let mut ledger = ServiceLedger::default();
                let declare = ServiceAction::Declare {
                    provider,
                    service,
                    previous: None,
                    capable: true,
                    enabled: true,
                };
                let record = ledger.author(anchor, &auth, &signer, declare).unwrap();
                ledger = ledger.merge(anchor, &auth, &[record]).unwrap();
                let mut rule = ServiceRule::default();
                rule.set_peer_allowed(local, true);
                let grant = ServiceAction::SetRule {
                    provider,
                    service,
                    previous: None,
                    rule,
                };
                let record = ledger.author(anchor, &auth, &signer, grant).unwrap();
                ledger = ledger.merge(anchor, &auth, &[record]).unwrap();
                let updated = |change| {
                    let record = ledger.author(anchor, &auth, &signer, change).unwrap();
                    Arc::new(ServiceAccess {
                        local,
                        auth: auth.clone(),
                        ledger: ledger.merge(anchor, &auth, &[record]).unwrap(),
                    })
                };
                let denied = updated(ServiceAction::SetRule {
                    provider,
                    service,
                    previous: ledger.rule(provider, service).revision,
                    rule: ServiceRule::default(),
                });
                let stopped = updated(ServiceAction::Declare {
                    provider,
                    service,
                    previous: Some(ledger.declaration(provider, service).unwrap().revision),
                    capable: true,
                    enabled: false,
                });
                let access = Rc::new(RefCell::new(Arc::new(ServiceAccess {
                    local,
                    auth,
                    ledger,
                })));
                let current = access.clone();
                let (tx, starts) = mpsc::unbounded_channel();
                let peer = NodeId::from_bytes(*provider.as_bytes());
                let local = NodeId::from_bytes(*local.as_bytes());
                let feed = BrowserNotifications(Rc::new(Runtime {
                    sync: RefCell::new(NotificationSync::new(anchor.into(), local, [1; 32])),
                    access: Box::new(move || Some(current.borrow().clone())),
                    start: Box::new(move |sub| {
                        assert!(tx.send(sub).is_ok());
                        Ok(())
                    }),
                    commands: RefCell::default(),
                    clock: Cell::new(monotonic_ms),
                    wall: Cell::new(wall_ms),
                    lease_clock: RefCell::new(NotificationLeaseClock::new(0, 0)),
                    counters: Default::default(),
                    active: Cell::new(false),
                    ticking: Cell::new(false),
                    detached: Cell::new(false),
                    preferences: RefCell::default(),
                    routes: RefCell::default(),
                }));
                assert_eq!(feed.activate().unwrap(), "1");
                feed.set_preferences(&peer.to_string(), ENABLED).unwrap();
                Self {
                    feed,
                    peer,
                    starts,
                    access,
                    denied,
                    stopped,
                }
            }

            fn tick(&self, ms: u64) -> bool {
                let runtime = &self.feed.0;
                runtime.clock.set(ms);
                runtime.clock_tick(runtime.counters.session.get())
            }

            fn status(&self) -> NotificationHostStatus {
                serde_json::from_str(&self.feed.status().unwrap()).unwrap()
            }

            fn accept(&mut self, epoch: NotificationId) -> Subscription {
                let mut sub = self.starts.try_recv().unwrap();
                sub.link.ready(0).unwrap();
                let (_, bytes) = sub.outgoing.try_recv().unwrap();
                let WireFrame::Subscribe {
                    nonce,
                    preview: NotificationPreviewPolicy::Always,
                    ..
                } = WireFrame::decode(&bytes).unwrap()
                else {
                    panic!("expected a fresh subscription")
                };
                assert!(sub.link.receive_frame(WireFrame::Accepted {
                    nonce,
                    epoch,
                    origin_device_id: self.peer,
                }));
                assert_eq!(self.status().active_subscriptions, 1);
                sub
            }
        }

        fn post(epoch: NotificationId, preview: Option<&str>) -> WireFrame {
            WireFrame::Upsert {
                epoch,
                seq: NotificationCounter(1),
                birth: NotificationCounter(1),
                remaining_ms: 60_000,
                action_remaining_ms: 0,
                card: NotificationCardDto {
                    item_id: NotificationId([7; 16]),
                    revision: NotificationCounter(1),
                    app_name: "Garden".into(),
                    title: None,
                    preview: preview.map(String::from),
                    actions: vec![],
                },
            }
        }

        #[test]
        fn source_preview_change_recovers_without_a_preference_write_or_status_poll() {
            let mut page = Page::new();
            let first = NotificationId([2; 16]);
            let old = page.accept(first);
            assert!(old.link.receive_frame(post(first, Some("GardenBodyXYZ"))));
            old.link.ended();
            assert!(old.link.cancel.is_cancelled());
            assert!(page.status().enabled);
            assert_eq!(page.status().active_subscriptions, 0);
            assert!(matches!(page.feed.0.commands.take().as_slice(), [
                NotificationHostCommand::Show { .. }, NotificationHostCommand::ClearScope { epoch, .. }
            ] if *epoch == first));

            assert!(page.feed.0.ticking.get());
            assert!(page.tick(999));
            assert!(page.starts.try_recv().is_err());
            assert!(page.tick(1_000));
            let second = NotificationId([3; 16]);
            let new = page.accept(second);
            assert!(new.link.scope.generation > old.link.scope.generation);
            assert!(new.watch.is_none());
            old.link.ended();
            assert!(!old.link.receive_frame(post(first, Some("Late"))));
            assert!(page.feed.0.commands.borrow().is_empty());
            assert!(new.link.receive_frame(post(second, None)));
            let stale = serde_json::json!({
                "origin_device_id": page.peer, "epoch": first, "item_id": NotificationId([7; 16]),
                "revision": "1", "intent": "hide_local",
            });
            assert!(page.feed.send_intent(&stale.to_string(), false).is_err());
            assert!(matches!(page.feed.0.commands.take().as_slice(), [
                NotificationHostCommand::Show { item, .. }
            ] if item.epoch == second && item.card.app_name == "Garden" && item.card.preview.is_none()));
            assert!(page.starts.try_recv().is_err());
        }

        #[test]
        fn failed_openings_back_off_until_ack_and_never_race_carrier_recovery() {
            let mut page = Page::new();
            let mut at = 0;
            for delay in [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
                let attempt = page.starts.try_recv().unwrap();
                attempt.link.ended();
                at += delay;
                assert!(page.tick(at - 1));
                page.feed
                    .set_preferences(&page.peer.to_string(), ENABLED)
                    .unwrap();
                assert!(page.starts.try_recv().is_err());
                assert!(page.tick(at));
            }
            let active = page.accept(NotificationId([4; 16]));
            active.link.interrupted().unwrap();
            assert!(page.tick(at + 2_000));
            assert!(page.starts.try_recv().is_err());
            active.link.ended();
            assert!(page.tick(at + 3_000));
            assert!(page.starts.try_recv().is_ok());
        }

        #[test]
        fn lease_expiry_schedules_once_even_before_the_link_task_exits() {
            use miocube_core::notifications::DISPLAY_LEASE_MS;
            let mut page = Page::new_at(10_000, 130_000);
            let epoch = NotificationId([8; 16]);
            let mut expired = page.accept(epoch);
            assert!(expired.link.receive_frame(post(epoch, None)));
            page.feed.0.wall.set(11_000);
            assert!(page.tick(11_000));
            assert!(page.tick(10_000 + DISPLAY_LEASE_MS / 2 - 1));
            assert!(expired.outgoing.try_recv().is_err());
            assert!(page.tick(10_000 + DISPLAY_LEASE_MS / 2));
            let (_, bytes) = expired.outgoing.try_recv().unwrap();
            let challenge = WireFrame::decode(&bytes).unwrap();
            assert!(
                matches!(challenge, WireFrame::LeaseChallenge { epoch: challenged, .. } if challenged == epoch),
                "expected a lease challenge for the current epoch, got {challenge:?}"
            );
            assert!(page.tick(10_000 + DISPLAY_LEASE_MS - 1));
            assert!(expired.link.permitted());
            assert!(page.tick(10_000 + DISPLAY_LEASE_MS));
            assert!(expired.link.cancel.is_cancelled());
            assert!(page.feed.0.commands.borrow().iter().any(|command| matches!(command,
                NotificationHostCommand::ClearScope { epoch: cleared, .. } if *cleared == epoch
            )));
            assert!(page.starts.try_recv().is_err());
            assert!(page.tick(10_000 + DISPLAY_LEASE_MS + FIRST_RETRY_MS));
            let fresh = page.accept(NotificationId([9; 16]));
            expired.link.ended();
            assert!(page.tick(10_000 + DISPLAY_LEASE_MS + 2 * FIRST_RETRY_MS));
            assert!(fresh.link.permitted());
            assert!(page.starts.try_recv().is_err());
        }

        #[test]
        fn hiding_keeps_the_popup_window_until_real_retirement() {
            let mut page = Page::new();
            let mut epoch = NotificationId([4; 16]);
            let mut sub = page.accept(epoch);
            let card = |epoch, number: u8| {
                let mut frame = post(epoch, None);
                if let WireFrame::Upsert {
                    seq, birth, card, ..
                } = &mut frame
                {
                    *seq = NotificationCounter(number.into());
                    *birth = *seq;
                    card.item_id = NotificationId([number; 16]);
                }
                frame
            };
            let runtime = page.feed.0.clone();
            let popups = || {
                runtime
                    .commands
                    .take()
                    .into_iter()
                    .filter_map(|command| match command {
                        NotificationHostCommand::Show { popup, .. } => Some(popup),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            // Drive the same adapter across three activations. Each new
            // subscription restarts its wire sequence, not the popup budget.
            for number in 1..=3 {
                assert!(page.tick(u64::from(number) * 1000));
                assert!(sub.link.receive_frame(card(epoch, number)));
            }
            assert_eq!(popups(), [true, true, true]);
            page.feed.suspend_page_hidden();
            assert!(sub.link.cancel.is_cancelled());
            assert_eq!(page.feed.activate().unwrap(), "2");
            epoch = NotificationId([5; 16]);
            sub = page.accept(epoch);
            assert!(page.tick(6_000));
            assert!(sub.link.receive_frame(card(epoch, 1)));
            assert_eq!(popups(), [false]);
            assert!(page.tick(11_001));
            assert!(sub.link.receive_frame(card(epoch, 2)));
            assert_eq!(popups(), [true]);

            page.feed.suspend_page_hidden();
            page.feed.suspend();
            assert_eq!(page.feed.activate().unwrap(), "3");
            epoch = NotificationId([6; 16]);
            sub = page.accept(epoch);
            for number in 1..=3 {
                assert!(sub.link.receive_frame(card(epoch, number)));
            }
            assert_eq!(popups(), [true, true, true]);
        }

        #[test]
        fn disabled_choices_do_not_displace_an_active_source() {
            let mut page = Page::new();
            let epoch = NotificationId([2; 16]);
            let sub = page.accept(epoch);
            for n in 1..=32 {
                let disabled = NodeId::from_bytes(
                    *SigningKey::from_bytes(&[n; 32]).verifying_key().as_bytes(),
                );
                page.feed
                    .set_preferences(&disabled.to_string(), "{}")
                    .unwrap();
            }
            assert_eq!(page.feed.0.preferences.borrow().len(), 1);
            assert!(sub.link.receive_frame(post(epoch, None)));
            assert!(matches!(page.feed.0.commands.take().as_slice(),
                [NotificationHostCommand::Show { item, .. }] if item.epoch == epoch
            ));
        }

        #[test]
        fn withdrawing_consent_or_access_during_backoff_cancels_the_retry() {
            for reason in ["disabled", "revoked", "stopped", "gate", "closed"] {
                let mut page = Page::new();
                let old = page.accept(NotificationId([5; 16]));
                let watch = old.watch.unwrap();
                old.link.ended();
                assert!(!watch.is_cancelled());
                match reason {
                    "disabled" => page
                        .feed
                        .set_preferences(&page.peer.to_string(), "{}")
                        .unwrap(),
                    "revoked" => *page.access.borrow_mut() = page.denied.clone(),
                    "stopped" => *page.access.borrow_mut() = page.stopped.clone(),
                    "gate" => watch.cancel(),
                    "closed" => page.feed.0.detach(),
                    _ => unreachable!(),
                }
                page.feed.0.enforce_access();
                assert!(watch.is_cancelled());
                assert!(!page.tick(60_000));
                assert!(!page.status().enabled);
                assert!(page.starts.try_recv().is_err());
            }
        }

        #[test]
        fn hiding_cancels_backoff_and_the_old_clock_cannot_drive_a_new_session() {
            let mut page = Page::new();
            let old = page.accept(NotificationId([6; 16]));
            old.link.ended();
            assert_eq!(page.feed.user_session().as_deref(), Some("1"));
            page.feed.suspend_page_hidden();
            assert_eq!(page.feed.user_session(), None);
            assert!(!page.tick(60_000));
            assert!(page.starts.try_recv().is_err());
            assert_eq!(page.feed.activate().unwrap(), "2");
            assert_eq!(page.feed.user_session().as_deref(), Some("2"));
            let fresh = page.accept(NotificationId([7; 16]));
            assert_eq!(fresh.link.scope.user_session, NotificationCounter(2));
            old.link.ended();
            assert!(!page.feed.0.clock_tick(1));
            assert!(page.tick(61_000));
            assert_eq!(page.status().active_subscriptions, 1);
            assert!(page.starts.try_recv().is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_core::{notifications::WireFrame, service_policy::Service};

    #[test]
    fn viewer_preferences_are_opt_in_and_never_grant_capture() {
        let defaults = receive_preferences("{}").unwrap();
        assert!(!defaults.enabled && !defaults.allow_reply && !defaults.allow_dismiss);
        assert_eq!(defaults.preview, NotificationPreviewPolicy::WhenUnlocked);
        let prefs = receive_preferences(r#"{"enabled":true,"preview":"never","allow_reply":true}"#)
            .unwrap();
        assert!(prefs.enabled && prefs.allow_reply && !prefs.allow_dismiss);
        assert_eq!(prefs.preview, NotificationPreviewPolicy::Never);
        for invalid in [
            r#"{"guests":true}"#,
            r#"{"app_allowlist":[]}"#,
            r#"{"direction":"provide"}"#,
        ] {
            assert!(receive_preferences(invalid).is_none());
        }
        assert!(!Service::Notifications.guest_supported());
    }

    #[test]
    fn popup_keys_are_scoped_and_opaque() {
        let origin = NodeId::from_bytes([7; 32]);
        let epoch = NotificationId([8; 16]);
        let item = NotificationId([9; 16]);
        let tag = popup_tag(origin, epoch, item);
        assert_eq!(tag, popup_tag(origin, epoch, item));
        assert_ne!(tag, popup_tag(NodeId::from_bytes([6; 32]), epoch, item));
        assert_ne!(tag, popup_tag(origin, item, epoch));
        assert_ne!(tag, hex::encode(item.0));
    }

    #[test]
    fn scope_clear_keeps_origin_session_and_epoch() {
        let peer = NodeId::from_bytes([7; 32]);
        let scope = receive_scope(peer, 2, 19);
        assert_eq!(scope.direction, Direction::Receive);
        assert_eq!(scope.generation, NotificationCounter(19));
        let epoch = NotificationId([3; 16]);
        assert_eq!(
            clear(scope, epoch),
            NotificationHostCommand::ClearScope {
                origin_device_id: peer,
                epoch,
                user_session: NotificationCounter(2)
            }
        );
    }

    #[test]
    fn exactly_one_length_prefix_and_bounded_allocation() {
        let frame = WireFrame::Subscribe {
            nonce: NotificationId([1; 16]),
            preview: NotificationPreviewPolicy::WhenUnlocked,
            dismiss: true,
            reply: false,
        };
        let wire = frame.encode().unwrap();
        let mut bytes = frame_buffer(wire[..4].try_into().unwrap()).unwrap();
        bytes[4..].copy_from_slice(&wire[4..]);
        assert_eq!(WireFrame::decode(&bytes).unwrap(), frame);
        assert!(frame_buffer([0; 4]).is_err());
        assert!(frame_buffer(8193u32.to_be_bytes()).is_err());
        assert!(WireFrame::decode(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn drawer_cannot_supply_stream_access_or_a_provider_event() {
        let mut value = serde_json::json!({
            "origin_device_id": NodeId::from_bytes([4; 32]),
            "epoch": NotificationId([5; 16]), "item_id": NotificationId([6; 16]),
            "revision": "9007199254740993", "intent":"click"
        });
        let input: Intent = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(input.revision.0, 9007199254740993);
        assert_eq!(input.origin_device_id, NodeId::from_bytes([4; 32]));
        assert_eq!(input.epoch, NotificationId([5; 16]));
        assert_eq!(input.item_id, NotificationId([6; 16]));
        assert_eq!(input.intent, NotificationIntent::Click);
        value["stream_permitted"] = true.into();
        assert!(serde_json::from_value::<Intent>(value.clone()).is_err());
        value.as_object_mut().unwrap().remove("stream_permitted");
        value["intent"] = serde_json::json!({"post":{}});
        assert!(serde_json::from_value::<Intent>(value).is_err());
    }
}

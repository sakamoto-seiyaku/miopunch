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
pub use wasm::BrowserNotifications;
#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::{Link, NodeCounters, Runtime, Subscription};

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use crate::error;
    use miocube_core::{
        business_channel::{BusinessChannel, ChannelFailure, ChannelReader},
        notifications::{
            MAX_SUBSCRIPTIONS, NotificationEffect as Effect, NotificationInput as Input,
            NotificationSync, Suspension, WireFrame,
        },
        service_policy::{Service, ServiceAccess, now},
    };
    use miocube_types::NetworkId;
    use n0_future::time::{Instant, sleep};
    use p2panda_core::VerifyingKey;
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        rc::Rc,
        sync::Arc,
        time::Duration,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use wasm_bindgen::prelude::*;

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

    struct Route {
        scope: NotificationScope,
        cancel: CancellationToken,
        outgoing: mpsc::Sender<(u64, Vec<u8>)>,
        carrier: u64,
        epoch: Option<NotificationId>,
        challenge: Option<(NotificationId, NotificationCounter)>,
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
        callback: js_sys::Function,
        access: Box<dyn Fn() -> Option<Arc<ServiceAccess>>>,
        start: Box<dyn Fn(Subscription) -> Result<(), JsValue>>,
        counters: Rc<NodeCounters>,
        active: Cell<bool>,
        ticking: Cell<bool>,
        detached: Cell<bool>,
        preferences: RefCell<BTreeMap<NodeId, NotificationPreferencesDto>>,
        routes: RefCell<BTreeMap<NodeId, Route>>,
        started: Instant,
        wall_start: u64,
    }

    impl Runtime {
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
                wall_start: js_sys::Date::now() as u64,
            }))
        }

        // All callers run on the page executor. No await or external UI
        // listener inside a step. A blocked data sink never blocks revocation.
        fn step(&self, input: Input) {
            // Some browser monotonic clocks stop during OS sleep. The core
            // clamps regressions and checks expiry before applying any input.
            let elapsed = (self.started.elapsed().as_millis() as u64)
                .max((js_sys::Date::now() as u64).saturating_sub(self.wall_start));
            let effects = self.sync.borrow_mut().step(elapsed, input);
            let mut failed = Vec::new();
            for effect in effects {
                match effect {
                    Effect::Send { scope, frame } => {
                        let mut routes = self.routes.borrow_mut();
                        let Some(route) = routes.get_mut(&scope.peer).filter(|r| r.scope == scope)
                        else {
                            continue;
                        };
                        if let WireFrame::Revalidate {
                            nonce, generation, ..
                        } = &frame
                        {
                            route.challenge = Some((*nonce, *generation));
                        }
                        if route.cancel.is_cancelled()
                            || !frame.encode().is_ok_and(|bytes| {
                                route.outgoing.try_send((route.carrier, bytes)).is_ok()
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
                        ) && !self
                            .routes
                            .borrow()
                            .get(&scope.peer)
                            .is_some_and(|r| r.scope == scope && !r.cancel.is_cancelled())
                        {
                            continue;
                        }
                        if !self.emit(&command) {
                            failed.push(scope);
                        }
                    }
                    Effect::CancelScope { scope } => {
                        let mut routes = self.routes.borrow_mut();
                        if routes.get(&scope.peer).is_some_and(|r| r.scope == scope) {
                            routes.remove(&scope.peer).unwrap().cancel.cancel();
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
                .routes
                .borrow()
                .values()
                .filter(|r| {
                    r.cancel.is_cancelled() || access.notification_access(r.scope, true).is_none()
                })
                .map(|r| r.scope)
                .collect();
            for scope in revoked {
                self.preferences.borrow_mut().remove(&scope.peer);
                self.revoke(scope);
            }
        }

        fn open(
            self: &Rc<Self>,
            peer: NodeId,
            preferences: NotificationPreferencesDto,
        ) -> Result<(), JsValue> {
            if !self.active.get() || self.routes.borrow().len() >= MAX_SUBSCRIPTIONS {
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
                .and_then(|a| a.notification_access(scope, preferences.enabled))
                .ok_or_else(denied)?;
            self.counters.generation.set(generation);
            let cancel = CancellationToken::new();
            let (sender, outgoing) = mpsc::channel(2);
            self.routes.borrow_mut().insert(
                peer,
                Route {
                    scope,
                    cancel: cancel.clone(),
                    outgoing: sender,
                    carrier: 0,
                    epoch: None,
                    challenge: None,
                    accepted: false,
                },
            );
            self.step(Input::Open {
                scope,
                access,
                preferences,
            });
            let link = Link {
                runtime: self.clone(),
                scope,
                cancel,
                opened: Cell::new(false),
                writing: Cell::new(false),
            };
            if !link.permitted() || (self.start)(Subscription { link, outgoing }).is_err() {
                self.revoke(scope);
                return Err(denied());
            }
            self.start_clock();
            Ok(())
        }

        // One timer for the entire node, only while subscriptions exist.
        fn start_clock(self: &Rc<Self>) {
            if self.ticking.replace(true) {
                return;
            }
            let weak = Rc::downgrade(self);
            let session = self.counters.session.get();
            wasm_bindgen_futures::spawn_local(async move {
                loop {
                    sleep(Duration::from_millis(50)).await;
                    let Some(runtime) = weak.upgrade() else { break };
                    if !runtime.active.get() || runtime.counters.session.get() != session {
                        break;
                    }
                    if runtime.routes.borrow().is_empty() {
                        runtime.ticking.set(false);
                        break;
                    }
                    runtime.tick();
                }
            });
        }

        fn suspend(&self, reason: Suspension) {
            if self.active.replace(false) {
                self.ticking.set(false);
                self.step(Input::Suspend {
                    user_session: NotificationCounter(self.counters.session.get()),
                    reason,
                });
            }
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
    }

    #[wasm_bindgen]
    pub struct BrowserNotifications(pub(crate) Rc<Runtime>);

    impl Drop for BrowserNotifications {
        fn drop(&mut self) {
            self.0.detach();
        }
    }

    #[wasm_bindgen]
    impl BrowserNotifications {
        pub fn activate(&self) -> Result<String, JsValue> {
            let runtime = &self.0;
            runtime.enforce_access();
            if runtime.detached.get() {
                return Err(denied());
            }
            if runtime.active.get() {
                return Ok(runtime.counters.session.get().to_string());
            }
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
            let preferences = runtime.preferences.borrow().clone();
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
            runtime.enforce_access();
            let old = runtime.routes.borrow().get(&peer).map(|r| r.scope);
            if let Some(scope) = old {
                if runtime.preferences.borrow().get(&peer) == Some(&prefs) {
                    return Ok(());
                }
                runtime.revoke(scope);
            }
            runtime.preferences.borrow_mut().remove(&peer);
            if prefs.enabled {
                if runtime.preferences.borrow().len() >= MAX_SUBSCRIPTIONS {
                    return Err(denied());
                }
                runtime.open(peer, prefs.clone())?;
                runtime.preferences.borrow_mut().insert(peer, prefs);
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
        pub(crate) outgoing: mpsc::Receiver<(u64, Vec<u8>)>,
    }

    pub(crate) struct Link {
        runtime: Rc<Runtime>,
        pub(crate) scope: NotificationScope,
        pub(crate) cancel: CancellationToken,
        opened: Cell<bool>,
        writing: Cell<bool>,
    }

    impl Link {
        pub(crate) fn permitted(&self) -> bool {
            !self.cancel.is_cancelled()
                && self.runtime.active.get()
                && (self.runtime.access)()
                    .and_then(|a| a.notification_access(self.scope, true))
                    .is_some()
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
                    route.challenge = None;
                    route.carrier += 1;
                }
                self.runtime.step(Input::Interrupted { scope: self.scope });
            }
            // Never finish a partially handed-off action on a new carrier.
            if (self.writing.get() && self.opened.get()) || !self.permitted() {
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

        pub(crate) async fn io(
            &self,
            channel: Arc<BusinessChannel>,
            mut outgoing: mpsc::Receiver<(u64, Vec<u8>)>,
        ) -> Result<(), ChannelFailure> {
            let (mut writer, mut reader) = BusinessChannel::direct_io(channel);
            let send = async {
                while let Some((carrier, bytes)) = outgoing.recv().await {
                    if !self.permitted() {
                        break;
                    }
                    if !self
                        .runtime
                        .routes
                        .borrow()
                        .get(&self.scope.peer)
                        .is_some_and(|r| r.scope == self.scope && r.carrier == carrier)
                    {
                        continue;
                    }
                    self.writing.set(true);
                    writer.write_bytes(bytes.into()).await?;
                    self.writing.set(false);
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
                    if !self.permitted() {
                        return Ok::<(), ChannelFailure>(());
                    }
                    // Track only acknowledged carriers for status. A stale tail
                    // ignored by the reducer must not increment the count.
                    let accepted = {
                        let mut routes = self.runtime.routes.borrow_mut();
                        let Some(route) = routes.get_mut(&self.scope.peer) else {
                            return Ok(());
                        };
                        match &frame {
                            WireFrame::Accepted { epoch, .. } if route.epoch.is_none() => {
                                route.epoch = Some(*epoch);
                                true
                            }
                            WireFrame::LiveSet {
                                epoch,
                                nonce,
                                generation,
                                ..
                            } if route.epoch == Some(*epoch)
                                && route.challenge == Some((*nonce, *generation)) =>
                            {
                                route.challenge = None;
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
                        return Ok(());
                    }
                    if accepted {
                        if let Some(route) =
                            self.runtime.routes.borrow_mut().get_mut(&self.scope.peer)
                        {
                            route.accepted = true;
                        }
                        self.runtime.changed();
                    }
                }
            };
            tokio::select! {
                result = send => result,
                result = receive => result,
            }
        }
    }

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

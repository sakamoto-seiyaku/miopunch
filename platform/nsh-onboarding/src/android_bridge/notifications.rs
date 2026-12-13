//! Private Android user bridge. Only the already policy-filtered feed goes to
//! NSH. SystemUI receives identifiers and timeouts, never a card's contents.
use miocube_types::{
    NodeId,
    notifications::{
        NotificationCapabilityState as Capability, NotificationCounter as Counter,
        NotificationFeedItemDto, NotificationHostCommand as Command,
        NotificationHostEvent as Event, NotificationId, NotificationIntent, NotificationSourceKind,
    },
};
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NotificationPermissionState {
    pub listener_granted: bool,
    pub listener_connected: bool,
    pub post_notifications: bool,
    pub locked: bool,
    pub unsupported: bool,
    pub channel_blocked: bool,
}

impl NotificationPermissionState {
    fn from_flags(flags: i32) -> Self {
        Self {
            listener_granted: flags & 1 != 0,
            listener_connected: flags & 2 != 0,
            post_notifications: flags & 4 != 0,
            locked: flags & 8 != 0,
            unsupported: flags & 16 != 0,
            channel_blocked: flags & 32 != 0,
        }
    }

    fn capabilities(self) -> (Capability, Capability, Capability) {
        use Capability::*;
        if self.unsupported {
            return (Unsupported, Unsupported, Unsupported);
        }
        if self.locked {
            return (Suspended, Suspended, Suspended);
        }
        let capture = if !self.listener_granted {
            PermissionRequired
        } else if !self.listener_connected {
            Detached
        } else {
            Ready
        };
        let popup = if !self.post_notifications {
            PermissionRequired
        } else if self.channel_blocked {
            Denied
        } else {
            Ready
        };
        (capture, Ready, popup)
    }
}

fn command_session(command: &Command) -> Counter {
    match command {
        Command::Show { user_session, .. }
        | Command::Hide { user_session, .. }
        | Command::ClearScope { user_session, .. }
        | Command::Pending { user_session, .. }
        | Command::Result { user_session, .. }
        | Command::Invoke { user_session, .. }
        | Command::Navigate { user_session, .. } => *user_session,
    }
}

fn platform_event(raw: &str) -> Option<Event> {
    if raw.len() > 64 * 1024 {
        return None;
    }
    let mut event = serde_json::from_str::<Event>(raw).ok()?;
    match &mut event {
        Event::Post { post, .. } => {
            if post.lifetime.0 == 0 || post.revision.0 == 0 || post.app_id.len() > 256 {
                return None;
            }
            if post.source != NotificationSourceKind::Ordinary || post.sensitive {
                post.title = None;
                post.preview = None;
                post.single_remote_input = false;
            }
            // The listener has scanned the raw pair. Core prepare_post scans
            // the cleaned pair again under each recipient's preview policy.
        }
        Event::Remove { .. } | Event::Outcome { .. } => {}
        Event::Intent {
            intent: NotificationIntent::Click | NotificationIntent::HideLocal,
            ..
        } => {}
        _ => return None,
    }
    Some(event)
}

type CardKey = (NodeId, NotificationId, NotificationId);

struct VisibleCard {
    item: NotificationFeedItemDto,
    received: Instant,
}

impl VisibleCard {
    fn snapshot(&self, now: Instant) -> Option<NotificationFeedItemDto> {
        let elapsed = now.duration_since(self.received).as_millis();
        if elapsed >= u128::from(self.item.remaining_ms) {
            return None;
        }
        let mut item = self.item.clone();
        item.remaining_ms -= elapsed as u32;
        item.action_remaining_ms = item.action_remaining_ms.saturating_sub(elapsed as u32);
        if item.action_remaining_ms == 0 {
            item.card.actions.clear();
        }
        Some(item)
    }
}

#[derive(Default)]
struct Feed {
    cards: BTreeMap<CardKey, VisibleCard>,
    effects: VecDeque<Command>,
}

impl Feed {
    // All persistent UI state is the current set, not a replay queue. Pending,
    // Result and Navigate are consumed once by the interactive workbench.
    fn apply(&mut self, command: Command) -> Option<String> {
        match &command {
            Command::Show { item, popup, .. } => {
                let key = (item.origin_device_id, item.epoch, item.card.item_id);
                self.cards.insert(
                    key,
                    VisibleCard {
                        item: item.clone(),
                        received: Instant::now(),
                    },
                );
                Some(serde_json::json!({"show": {
                    "origin_device_id": key.0, "epoch": key.1, "item_id": key.2,
                    "revision": item.card.revision, "remaining_ms": item.remaining_ms, "popup": popup
                }}).to_string())
            }
            Command::Hide {
                origin_device_id,
                epoch,
                item_id,
                ..
            } => {
                self.cards.remove(&(*origin_device_id, *epoch, *item_id));
                serde_json::to_string(&command).ok()
            }
            Command::ClearScope {
                origin_device_id,
                epoch,
                ..
            } => {
                self.cards
                    .retain(|(peer, id, _), _| peer != origin_device_id || id != epoch);
                self.effects.retain(|effect| {
                    !matches!(effect,
                    Command::Pending { epoch: id, origin_device_id: peer, .. }
                    | Command::Result { epoch: id, origin_device_id: peer, .. }
                    if id == epoch && peer == origin_device_id)
                });
                serde_json::to_string(&command).ok()
            }
            Command::Invoke { .. } => serde_json::to_string(&command).ok(),
            Command::Pending { .. } | Command::Result { .. } | Command::Navigate { .. } => {
                if self.effects.len() == 256 {
                    self.effects.pop_front();
                }
                self.effects.push_back(command);
                None
            }
        }
    }
}

/// For the authenticated, in-process workbench only. Drop the entire previous
/// view on None or a changed user_session, including any outstanding actions.
pub struct NotificationView {
    pub user_session: Counter,
    pub items: Vec<NotificationFeedItemDto>,
    pub effects: Vec<Command>,
}

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub use host::{
    attach_android_notifications, detach_android_notifications, notification_view,
    send_notification_event,
};

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub(super) use host::{bind, can_invoke, current, event};

#[cfg(all(target_os = "android", feature = "host-runtime"))]
mod host {
    use super::*;
    use crate::android_bridge::{android_host_snapshot, runtime};
    use miocube_native::{
        native_client::NativeClient,
        native_notifications::{NativeNotifications, Suspension},
        service_policy::Service,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    struct Session {
        generation: u64,
        user: Counter,
        native: Arc<NativeNotifications>,
        events: mpsc::Sender<Event>,
        feed: Feed,
    }

    static ACTIVE: Mutex<Option<Session>> = Mutex::new(None);

    impl Session {
        fn matches(&self, generation: u64, user: Counter) -> bool {
            self.generation == generation && self.user == user && !self.events.is_closed()
        }
    }

    pub(crate) fn bind(generation: u64, flags: i32) -> i64 {
        let Some(client) = android_host_snapshot().client_for(generation) else {
            return 0;
        };
        let state = NotificationPermissionState::from_flags(flags);
        attach_android_notifications(&client, generation, state).map_or(0, |user| user.0 as i64)
    }

    /// Called by the HostService worker after commit and again on user changes.
    pub fn attach_android_notifications(
        client: &NativeClient,
        lease_generation: u64,
        state: NotificationPermissionState,
    ) -> Option<Counter> {
        let mut active = ACTIVE.lock().unwrap();
        let held = android_host_snapshot().client_for(lease_generation)?;
        if !std::ptr::eq(held.as_ref(), client) {
            return None;
        }
        if let Some(old) = active.take() {
            let reason = if state.locked {
                Suspension::Locked
            } else if !state.listener_granted || !state.listener_connected {
                Suspension::PermissionLost
            } else {
                Suspension::UserChanged
            };
            old.native.detach_bridge(old.user, reason);
        }
        let native = client.notifications();
        let (capture, receive, popup) = state.capabilities();
        native.set_capabilities(capture, receive, popup);
        if receive != Capability::Ready {
            return None;
        }
        let handle = native.attach_bridge();
        let user = handle.user_session;
        if handle.events.is_closed() {
            return None;
        }
        *active = Some(Session {
            generation: lease_generation,
            user,
            native: native.clone(),
            events: handle.events,
            feed: Feed::default(),
        });
        runtime().spawn(forward(lease_generation, user, handle.commands));
        Some(user)
    }

    pub fn detach_android_notifications(lease_generation: u64) {
        let mut active = ACTIVE.lock().unwrap();
        if let Some(old) = active.take_if(|s| s.generation == lease_generation) {
            old.native.detach_bridge(old.user, Suspension::Detached);
        }
    }

    async fn forward(generation: u64, user: Counter, mut commands: mpsc::Receiver<Command>) {
        while let Some(command) = commands.recv().await {
            if command_session(&command) != user {
                continue;
            }
            let payload = {
                let mut active = ACTIVE.lock().unwrap();
                let Some(session) = active.as_mut().filter(|s| s.matches(generation, user)) else {
                    break;
                };
                if android_host_snapshot().client_for(generation).is_none() {
                    break;
                }
                session.feed.apply(command)
            };
            if let Some(json) = payload
                && !super::java::command(generation, user, Some(&json))
            {
                break;
            }
        }
        let mut active = ACTIVE.lock().unwrap();
        if let Some(old) = active.take_if(|s| s.generation == generation && s.user == user) {
            drop(active);
            old.native.detach_bridge(user, Suspension::Detached);
            super::java::command(generation, user, None);
        }
    }

    pub(crate) fn current(generation: u64, user: Counter, capture: bool) -> bool {
        let Some(client) = android_host_snapshot().client_for(generation) else {
            return false;
        };
        let status = client.notification_status();
        let ready = if capture {
            status.enabled && status.capture == Capability::Ready
        } else {
            status.receive == Capability::Ready
        };
        ready
            && ACTIVE
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.matches(generation, user))
    }

    // Only called on Android's notification worker. Re-read the provider's
    // committed peer rule after queueing and before invoking an OS handle.
    pub(crate) fn can_invoke(generation: u64, user: Counter, recipient: &str) -> bool {
        let Some(client) = android_host_snapshot().client_for(generation) else {
            return false;
        };
        if !current(generation, user, true) {
            return false;
        }
        let allowed = runtime().block_on(async {
            let rule = client.service_rule_status(Service::Notifications);
            matches!(tokio::time::timeout(std::time::Duration::from_millis(250), rule).await,
                Ok(Ok(policy)) if recipient.parse().is_ok_and(|peer| policy.rule.allows_member(peer)))
        });
        allowed && current(generation, user, true)
    }

    pub(crate) fn event(generation: u64, json: &str) -> bool {
        let Some(event) = platform_event(json) else {
            return false;
        };
        submit(generation, event)
    }

    /// Wave 3 submits only typed user preferences and explicit local intents.
    pub fn send_notification_event(generation: u64, event: Event) -> bool {
        matches!(event, Event::Preferences { .. } | Event::Intent { .. })
            && submit(generation, event)
    }

    fn submit(generation: u64, event: Event) -> bool {
        let user = match &event {
            Event::Preferences { user_session, .. }
            | Event::Intent { user_session, .. }
            | Event::Post { user_session, .. }
            | Event::Remove { user_session, .. }
            | Event::Outcome { user_session, .. } => *user_session,
            _ => return false,
        };
        if !current(generation, user, matches!(event, Event::Post { .. })) {
            return false;
        }
        ACTIVE
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.matches(generation, user) && s.events.try_send(event).is_ok())
    }

    pub fn notification_view(generation: u64) -> Option<NotificationView> {
        android_host_snapshot().client_for(generation)?;
        let mut active = ACTIVE.lock().unwrap();
        let session = active.as_mut().filter(|s| s.matches(generation, s.user))?;
        let now = Instant::now();
        Some(NotificationView {
            user_session: session.user,
            items: session
                .feed
                .cards
                .values()
                .filter_map(|card| card.snapshot(now))
                .collect(),
            effects: session.feed.effects.drain(..).collect(),
        })
    }
}

#[cfg(target_os = "android")]
pub use java::{notification_permission_state, open_listener_settings};

#[cfg(target_os = "android")]
pub(super) mod java {
    use super::*;
    use nsh::jni::{
        JNIEnv, JavaVM,
        errors::Result as JniResult,
        objects::{GlobalRef, JClass, JObject, JValue},
    };
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::OnceLock,
    };

    // Resolve the application class on the Java caller's class loader. Never
    // retain a service, Activity, local JNI reference or thread-local JNIEnv.
    static BRIDGE: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();

    pub(crate) fn init(env: &mut JNIEnv, class: JClass) -> JniResult<()> {
        let _ = BRIDGE.set((env.get_java_vm()?, env.new_global_ref(class)?));
        Ok(())
    }

    fn call<T>(f: impl FnOnce(&mut JNIEnv, &GlobalRef) -> JniResult<T>) -> Option<T> {
        catch_unwind(AssertUnwindSafe(|| {
            let (vm, class) = BRIDGE.get()?;
            let mut env = vm.attach_current_thread().ok()?;
            if env.exception_check().ok()? {
                return None;
            }
            let result = env.with_local_frame(8, |env| f(env, class));
            if env.exception_check().ok()? {
                env.exception_clear().ok()?;
                return None;
            }
            result.ok()
        }))
        .ok()
        .flatten()
    }

    pub fn open_listener_settings() -> bool {
        call(|env, class| {
            env.call_static_method(class, "openNotificationListenerSettings", "()Z", &[])?
                .z()
        })
        .unwrap_or(false)
    }

    pub fn notification_permission_state() -> Option<NotificationPermissionState> {
        call(|env, class| {
            env.call_static_method(class, "notificationPermissionFlags", "()I", &[])?
                .i()
        })
        .map(NotificationPermissionState::from_flags)
    }

    #[cfg(feature = "host-runtime")]
    pub(super) fn command(generation: u64, user: Counter, json: Option<&str>) -> bool {
        call(|env, class| {
            let payload = match json {
                Some(json) => JObject::from(env.new_string(json)?),
                None => JObject::null(),
            };
            env.call_static_method(
                class,
                "notificationCommand",
                "(JJLjava/lang/String;)V",
                &[
                    JValue::Long(generation as i64),
                    JValue::Long(user.0 as i64),
                    JValue::Object(&payload),
                ],
            )?
            .v()
        })
        .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_types::notifications::NotificationCardDto;

    #[test]
    fn permission_planes_are_independent() {
        use Capability::*;
        let flags = |value| NotificationPermissionState::from_flags(value).capabilities();
        assert_eq!(flags(4), (PermissionRequired, Ready, Ready));
        assert_eq!(flags(5), (Detached, Ready, Ready));
        assert_eq!(flags(3), (Ready, Ready, PermissionRequired));
        assert_eq!(flags(7 | 32), (Ready, Ready, Denied));
        assert_eq!(flags(7 | 8), (Suspended, Suspended, Suspended));
        assert_eq!(flags(16), (Unsupported, Unsupported, Unsupported));
    }

    #[test]
    fn private_bridge_masks_before_enqueue_and_cannot_inject_preferences() {
        let raw = serde_json::json!({"post": {
            "user_session":"8", "post":{
                "lifetime":"1", "revision":"2", "app_id":"org.example.chat",
                "app_name":"Chat", "title":"private", "preview":"secret",
                "source":"ordinary", "ongoing":false, "foreground_service":false,
                "clearable":true, "private_or_hidden":false,
                "sensitive":true, "single_remote_input":true
            }
        }});
        let Some(Event::Post { post, user_session }) = platform_event(&raw.to_string()) else {
            panic!("valid Android post rejected");
        };
        assert_eq!(user_session, Counter(8));
        assert!(post.title.is_none() && post.preview.is_none() && !post.single_remote_input);
        let mut bad = raw;
        bad["post"]["post"]["key"] = "os-only".into();
        assert!(platform_event(&bad.to_string()).is_none());
        assert!(platform_event(r#"{"ready":{"user_session":"8"}}"#).is_none());
        let prefs = Event::Preferences {
            user_session: Counter(8),
            peer: NodeId::from_bytes([1; 32]),
            direction: miocube_types::notifications::NotificationDirection::Receive,
            preferences: Default::default(),
        };
        assert!(platform_event(&serde_json::to_string(&prefs).unwrap()).is_none());
    }

    #[test]
    fn mirror_metadata_is_content_free_and_updates_are_scope_exact() {
        let mut feed = Feed::default();
        let user_session = Counter(2);
        let origin_device_id = NodeId::from_bytes([1; 32]);
        let item_id = NotificationId([3; 16]);
        let show = |epoch, revision| Command::Show {
            user_session,
            item: NotificationFeedItemDto {
                origin_device_id,
                epoch: NotificationId([epoch; 16]),
                card: NotificationCardDto {
                    item_id,
                    revision: Counter(revision),
                    app_name: "PrivateApp".into(),
                    title: Some("Alice".into()),
                    preview: Some("private text".into()),
                    actions: vec![],
                },
                remaining_ms: 123,
                action_remaining_ms: 0,
            },
            popup: false,
        };
        assert_eq!(command_session(&show(4, 1)), user_session);
        feed.apply(show(4, 1));
        let metadata = feed.apply(show(4, 2)).unwrap();
        assert!(
            !metadata.contains("Alice")
                && !metadata.contains("private")
                && !metadata.contains("PrivateApp")
        );
        let payload: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(payload["show"]["revision"], "2");
        feed.apply(show(5, 1));
        assert_eq!(feed.cards.len(), 2);
        feed.apply(Command::ClearScope {
            user_session,
            origin_device_id,
            epoch: NotificationId([5; 16]),
        });
        assert_eq!(feed.cards.len(), 1);
        let visible = feed.cards.values().next().unwrap();
        assert_eq!(visible.item.card.revision, Counter(2));
        let later = visible.received + std::time::Duration::from_millis(122);
        assert_eq!(visible.snapshot(later).unwrap().remaining_ms, 1);
        assert!(
            visible
                .snapshot(later + std::time::Duration::from_millis(1))
                .is_none()
        );
        feed.apply(Command::Hide {
            user_session,
            origin_device_id,
            epoch: NotificationId([4; 16]),
            item_id,
        });
        assert!(feed.cards.is_empty());
    }
}

//! Private interactive feed. Only capability and count data cross Snapshot.
//! A card key includes its revision so a replacement never inherits a draft.
use crate::{
    Action, NotifSheetPage, Overlay, Snapshot, Ui,
    device_services_v3::service_switch,
    devices_v3, node,
    recovery_v3::{button_row, text_field},
    ui_kit::{self, ButtonVariant, UiPalette, action_button_sm, action_button_xs},
};
#[cfg(feature = "host-runtime")]
use miocube_native::native_notifications::{
    NotificationFilterError, validate_notification_filters,
};
use miocube_types::{
    NodeId,
    desktop_stream::ViewerInputIntent,
    host_ipc::AclService,
    notifications::{
        NotificationAction as CardAction, NotificationActionKind as Kind,
        NotificationActionOutcomeDto as Outcome, NotificationCapabilityState as Capability,
        NotificationClickTarget as Target, NotificationCounter as Counter,
        NotificationDirection as Direction, NotificationFeedItemDto as Item,
        NotificationHostCommand as Command, NotificationHostEvent as Event,
        NotificationHostStatus as Status, NotificationId as Id, NotificationIntent as Intent,
        NotificationPreferencesDto as Preferences, NotificationPreviewPolicy as Preview,
    },
};
use nsh_core::{
    element::{self, AnyElement, dynamic, when},
    prelude::*,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn active(s: &Snapshot) -> bool {
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    if s.web["offline"] == true {
        return false;
    }
    devices_v3::network_available(s) && !s.guest_mode
}

fn member(s: &Snapshot, peer: NodeId) -> Option<&node::Device> {
    if !active(s) {
        return None;
    }
    s.devices
        .iter()
        .find(|d| !d.own && d.id.parse::<NodeId>().ok() == Some(peer))
}

pub(super) fn permitted(s: &Snapshot, action: &Action) -> bool {
    use AclService::Notifications;
    match action {
        #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
        Action::Web(kind, args) if args["service"] == "notifications" => {
            *kind == "rule"
                && active(s)
                && s.administrator
                && args["provider"].as_str().is_some_and(|provider| {
                    args["peer"].as_str().is_some_and(|peer| {
                        peer != provider
                            && s.devices.iter().any(|d| d.id == provider && !d.own)
                            && s.devices.iter().any(|d| d.id == peer)
                    })
                })
        }
        Action::CreateGuest {
            service: Notifications,
            ..
        } => false,
        Action::SetLocalServiceEnabled {
            service: Notifications,
            ..
        } => active(s),
        Action::SetLocalServicePeerRule {
            service: Notifications,
            peer,
            ..
        } => member(s, *peer).is_some(),
        Action::SetRemoteProviderPolicy {
            service: Notifications,
            provider,
            ..
        } => s.administrator && member(s, *provider).is_some(),
        _ => true,
    }
}

fn now_ms() -> u64 {
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    return js_sys::Date::now() as u64;
    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64
    }
}

const MUTE_DURATION_MS: u64 = 30 * 60 * 1000;

fn wall_clock_now_ms() -> u64 {
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    return js_sys::Date::now() as u64;
    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

fn is_muted_at(until_ms: Option<u64>, now_ms: u64) -> bool {
    until_ms.is_some_and(|until| until > now_ms)
}

fn remaining_minutes_at(until_ms: Option<u64>, now_ms: u64) -> u64 {
    until_ms
        .and_then(|until| until.checked_sub(now_ms))
        .filter(|&remaining| remaining > 0)
        .map_or(0, |remaining| remaining.div_ceil(60_000))
}

pub(crate) struct Feed {
    pub session: Counter,
    pub commands: Vec<Command>,
    // Windows companion, Android and Web expose the live set. Standalone
    // Windows and the Linux mailbox may still deliver deltas.
    pub items: Option<Vec<Item>>,
}

#[cfg(all(feature = "host-runtime", any(windows, target_os = "linux")))]
pub(crate) fn event_session(event: &Event) -> Counter {
    match event {
        Event::Intent { user_session, .. } | Event::Preferences { user_session, .. } => {
            *user_session
        }
        _ => Counter(0),
    }
}

pub(super) type Key = (NodeId, Id, Id, Counter);
type Lifetime = (NodeId, Id, Id);

fn key(item: &Item) -> Key {
    (
        item.origin_device_id,
        item.epoch,
        item.card.item_id,
        item.card.revision,
    )
}

fn lifetime(item: &Item) -> Lifetime {
    (item.origin_device_id, item.epoch, item.card.item_id)
}

#[derive(Clone, PartialEq)]
struct Submission {
    action_id: Id,
    request_id: Option<Id>,
    denied: bool,
}

#[derive(Clone, PartialEq)]
struct Card {
    item: Item,
    received: u64,
    expires: u64,
    actions_until: u64,
    submitting: Vec<Submission>,
}

impl Card {
    fn token(&self, kind: Kind) -> Option<Id> {
        self.item
            .card
            .actions
            .iter()
            .find(|a| a.kind == kind && !self.submitting.iter().any(|s| s.action_id == a.action_id))
            .map(|a| a.action_id)
    }
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct Drawer {
    session: Option<Counter>,
    cards: Vec<Card>,
    // Hide immediately, even when a live-set read races the host's withdrawal.
    hidden: BTreeMap<Lifetime, u64>,
    pending: BTreeMap<(NodeId, Id, Id), (Key, u64)>,
    pub feedback: Option<&'static str>,
}

const SUBMITTED: &str = "已提交，等待确认…";

impl Drawer {
    pub(super) fn len(&self) -> usize {
        self.cards.len()
    }

    pub(super) fn reset(&mut self, session: Option<Counter>) {
        *self = Self {
            session,
            ..Self::default()
        };
    }

    fn show(&mut self, mut item: Item, now: u64) {
        let (peer, epoch, id, revision) = key(&item);
        if self.hidden.contains_key(&(peer, epoch, id)) {
            return;
        }
        let mut expires = now.saturating_add(item.remaining_ms.into());
        let mut actions_until = now.saturating_add(item.action_remaining_ms.into());
        let mut received = now;
        let mut submitting = Vec::new();
        if let Some(old) = self
            .cards
            .iter_mut()
            .find(|c| lifetime(&c.item) == (peer, epoch, id))
        {
            if old.item.card.revision > revision {
                return;
            }
            expires = expires.min(old.expires);
            received = old.received;
            if old.item.card.revision == revision {
                actions_until = actions_until.min(old.actions_until);
                submitting = std::mem::take(&mut old.submitting);
            }
            // Normalize ticking remainders so they do not remount editors.
            item.remaining_ms = old.item.remaining_ms;
            item.action_remaining_ms = old.item.action_remaining_ms;
            *old = Card {
                item,
                received,
                expires,
                actions_until,
                submitting,
            };
        } else {
            self.cards.insert(
                0,
                Card {
                    item,
                    received,
                    expires,
                    actions_until,
                    submitting,
                },
            );
        }
    }

    pub(super) fn apply_feed(
        &mut self,
        feed: Feed,
        command: Option<Command>,
        now: u64,
    ) -> Option<Target> {
        if self.session != Some(feed.session) {
            return None;
        }
        let mut target = None;
        for cmd in feed.commands.into_iter().chain(command) {
            if let Some(next) = self.apply(cmd, now) {
                target = Some(next);
            }
        }
        if let Some(items) = feed.items {
            let visible: BTreeSet<_> = items.iter().map(lifetime).collect();
            self.cards.retain(|c| visible.contains(&lifetime(&c.item)));
            for item in items {
                self.show(item, now);
            }
        }
        for card in &mut self.cards {
            // A denial can arrive before the snapshot in this same read. Only
            // lift the lock if the final authoritative actions still offer it.
            card.submitting.retain_mut(|submission| {
                !std::mem::take(&mut submission.denied)
                    || !card
                        .item
                        .card
                        .actions
                        .iter()
                        .any(|token| token.action_id == submission.action_id)
            });
        }
        target
    }

    fn expire(&mut self, now: u64) {
        self.cards.retain_mut(|c| {
            if c.actions_until <= now {
                c.item.card.actions.clear();
            }
            c.expires > now
        });
        self.hidden.retain(|_, until| *until > now);
        let previous = self.pending.len();
        self.pending.retain(|_, (_, until)| *until > now);
        if self.pending.len() < previous {
            self.feedback = Some(outcome_text(Outcome::Unknown));
        }
    }

    pub(super) fn apply(&mut self, command: Command, now: u64) -> Option<Target> {
        let session = match &command {
            Command::Show { user_session, .. }
            | Command::Hide { user_session, .. }
            | Command::ClearScope { user_session, .. }
            | Command::Pending { user_session, .. }
            | Command::Result { user_session, .. }
            | Command::Navigate { user_session, .. } => *user_session,
            Command::Invoke { .. } | Command::InvocationChecked { .. } => return None,
        };
        if self.session != Some(session) {
            return None;
        }
        match command {
            Command::Show { item, .. } => self.show(item, now),
            Command::Hide {
                origin_device_id,
                epoch,
                item_id,
                ..
            } => {
                self.cards
                    .retain(|c| lifetime(&c.item) != (origin_device_id, epoch, item_id));
            }
            Command::ClearScope {
                origin_device_id,
                epoch,
                ..
            } => {
                self.cards.retain(|c| {
                    c.item.origin_device_id != origin_device_id || c.item.epoch != epoch
                });
                self.hidden
                    .retain(|(peer, scope, _), _| *peer != origin_device_id || *scope != epoch);
                let before = self.pending.len();
                self.pending
                    .retain(|(peer, scope, _), _| *peer != origin_device_id || *scope != epoch);
                if self.pending.len() < before {
                    self.feedback = Some(outcome_text(Outcome::Unknown));
                }
            }
            Command::Pending {
                origin_device_id,
                epoch,
                item_id,
                revision,
                request_id,
                ..
            } => {
                let id = (origin_device_id, epoch, item_id, revision);
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    self.pending.entry((origin_device_id, epoch, request_id))
                {
                    slot.insert((id, now.saturating_add(60_000)));
                    if let Some(card) = self.cards.iter_mut().find(|c| key(&c.item) == id)
                        && let Some(submission) =
                            card.submitting.iter_mut().find(|s| s.request_id.is_none())
                    {
                        submission.request_id = Some(request_id);
                    }
                    self.feedback = Some("正在等待来源设备确认…");
                }
            }
            Command::Result {
                origin_device_id,
                epoch,
                request_id,
                outcome,
                ..
            } => {
                if let Some((id, _)) = self.pending.remove(&(origin_device_id, epoch, request_id)) {
                    if outcome == Outcome::Denied
                        && let Some(card) = self.cards.iter_mut().find(|c| key(&c.item) == id)
                        && let Some(submission) = card
                            .submitting
                            .iter_mut()
                            .find(|s| s.request_id == Some(request_id))
                    {
                        submission.denied = true;
                    }
                    self.feedback = Some(outcome_text(outcome));
                }
            }
            Command::Navigate { target, .. } => return Some(target),
            Command::Invoke { .. } | Command::InvocationChecked { .. } => {}
        }
        None
    }

    fn prepare_intent(&self, id: Key, intent: Intent, now: u64) -> Option<(usize, Event)> {
        let user_session = self.session?;
        let i = self.cards.iter().position(|c| {
            now < c.expires
                && if matches!(intent, Intent::HideLocal) {
                    lifetime(&c.item) == (id.0, id.1, id.2)
                } else {
                    key(&c.item) == id
                }
        })?;
        let card = &self.cards[i];
        if let Intent::Act { action_id, action } = &intent {
            if now >= card.actions_until || card.token(action.kind()) != Some(*action_id) {
                return None;
            }
            if let CardAction::Reply { text } = action
                && (text.trim().is_empty() || text.len() > 1024)
            {
                return None;
            }
        }
        Some((
            i,
            Event::Intent {
                user_session,
                origin_device_id: id.0,
                epoch: id.1,
                item_id: id.2,
                revision: id.3,
                intent,
            },
        ))
    }

    #[cfg(test)]
    pub(super) fn intent(&mut self, id: Key, intent: Intent, now: u64) -> Option<Event> {
        let mut submitted = None;
        self.submit_intent(id, intent, now, |event| {
            submitted = Some(event);
            true
        });
        submitted
    }

    pub(super) fn submit_intent(
        &mut self,
        id: Key,
        intent: Intent,
        now: u64,
        send: impl FnOnce(Event) -> bool,
    ) {
        // A failed enqueue never changes the visible card or reserves an action.
        let hiding = matches!(&intent, Intent::HideLocal);
        let action_id = match &intent {
            Intent::Act { action_id, .. } => Some(*action_id),
            _ => None,
        };
        let Some((index, event)) = self.prepare_intent(id, intent, now) else {
            self.feedback = Some(outcome_text(Outcome::Stale));
            return;
        };
        if !send(event) {
            self.feedback = Some("操作未提交，请检查连接后重新操作。");
        } else if hiding {
            let card = self.cards.remove(index);
            self.hidden.insert(lifetime(&card.item), card.expires);
        } else if let Some(action_id) = action_id {
            self.cards[index].submitting.push(Submission {
                action_id,
                request_id: None,
                denied: false,
            });
            self.feedback = Some(SUBMITTED);
        }
    }
}

pub(super) fn outcome_text(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Dispatched => "已发送至来源 App。",
        Outcome::ConfirmedRemoved => "已在来源设备清除。",
        Outcome::Stale => "操作已过期，请查看最新通知。",
        Outcome::Denied => "未获允许，请检查权限或回复内容。",
        Outcome::Unsupported => "来源 App 不支持此操作。",
        Outcome::Failed => "操作失败，请重新操作。",
        Outcome::Unknown => "结果未知，请先在来源设备确认。",
    }
}

#[derive(Clone, Default, PartialEq)]
struct Choices {
    provide: Option<Counter>,
    receive: bool,
    peers: BTreeSet<NodeId>,
    dismiss: bool,
    reply: bool,
    // Source identifiers never travel to a receiving device.
    blocked: BTreeSet<String>,
    muted: BTreeSet<(NodeId, String)>,
}

impl Choices {
    fn provide_preferences(&self, base: &Preferences) -> Preferences {
        Preferences {
            app_blocklist: self.blocked.iter().cloned().collect(),
            ..base.clone()
        }
    }

    #[cfg(feature = "host-runtime")]
    fn add_blocked_app(&mut self, app: String) -> Result<(), NotificationFilterError> {
        let mut candidate = self.provide_preferences(&Preferences::default());
        match candidate.app_blocklist.binary_search(&app) {
            Ok(_) => return Ok(()),
            Err(index) => candidate.app_blocklist.insert(index, app.clone()),
        }
        validate_notification_filters(&candidate)?;
        self.blocked.insert(app);
        Ok(())
    }

    fn hide_name(&mut self, peer: NodeId, name: String) -> bool {
        let selection = (peer, name);
        if self.muted.contains(&selection) {
            return true;
        }
        let mut candidate = self.receive_preferences(peer, &Preferences::default());
        candidate.hidden_app_names.push(selection.1.clone());
        #[cfg(feature = "host-runtime")]
        let legal = validate_notification_filters(&candidate).is_ok();
        // Web names come from already sanitized cards; the WASM gate
        // validates the whole submitted preference again.
        #[cfg(not(feature = "host-runtime"))]
        let legal = candidate.hidden_app_names.len() <= 128
            && candidate
                .hidden_app_names
                .iter()
                .map(String::len)
                .sum::<usize>()
                <= 8192
            && !selection.1.is_empty()
            && selection.1.len() <= 96;
        if !legal {
            return false;
        }
        self.muted.insert(selection);
        true
    }

    #[cfg(test)]
    fn subscriptions(
        &self,
        s: &Snapshot,
        user_session: Counter,
        preview: Preview,
    ) -> Subscriptions {
        self.subscriptions_with_mute(s, user_session, preview, false)
    }

    fn subscriptions_with_mute(
        &self,
        s: &Snapshot,
        user_session: Counter,
        preview: Preview,
        muted: bool,
    ) -> Subscriptions {
        let mut desired = Subscriptions::new();
        let base = Preferences {
            enabled: true,
            preview,
            allow_reply: self.reply,
            allow_dismiss: self.dismiss,
            ..Default::default()
        };
        if self.receive && !muted {
            for &peer in &self.peers {
                #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
                if crate::web_host::unavailable(s, &peer.to_string(), "notifications").is_some() {
                    continue;
                }
                if member(s, peer).is_some() {
                    desired.insert((peer, false), self.receive_preferences(peer, &base));
                }
            }
        }
        if self.provide == Some(user_session)
            && s.notifications.enabled
            && s.notifications.capture == Capability::Ready
            && let Some(local) = s.host_features.as_ref().and_then(|f| f.local_acl.as_ref())
            && let Some(row) = local
                .services
                .iter()
                .find(|r| r.service == AclService::Notifications)
        {
            for (&peer, &allowed) in &row.peer_rules {
                if allowed && member(s, peer).is_some() {
                    desired.insert((peer, true), self.provide_preferences(&base));
                }
            }
        }
        desired
    }

    fn receive_preferences(&self, peer: NodeId, base: &Preferences) -> Preferences {
        Preferences {
            enabled: self.receive && self.peers.contains(&peer),
            hidden_app_names: self
                .muted
                .iter()
                .filter(|(id, _)| *id == peer)
                .map(|(_, name)| name.clone())
                .collect(),
            ..base.clone()
        }
    }
}

type Subscriptions = BTreeMap<(NodeId, bool), Preferences>;

#[derive(Clone, Copy)]
pub(super) struct Panel {
    pub preview: Signal<Preview>,
    pub suspended: Signal<bool>,
    pub(crate) muted_until_ms: Signal<Option<u64>>,
    prefs: Signal<Choices>,
    pub(super) drawer: Signal<Drawer>,
    sent: Signal<Subscriptions>,
    status: Signal<Status>,
    notice: Signal<Option<&'static str>>,
}

impl Panel {
    pub(super) fn new() -> Self {
        Self {
            preview: signal(Preview::default()),
            suspended: signal(false),
            muted_until_ms: signal(None),
            prefs: signal(Choices::default()),
            drawer: signal(Drawer::default()),
            sent: signal(Subscriptions::new()),
            status: signal(Status::default()),
            notice: signal(None),
        }
    }
}

impl Ui {
    pub(super) fn mount_notifications(self) {
        #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
        {
            let scope = computed(move || self.state.with(|s| s.scope));
            effect(move || {
                node::web_backend::watch_notifications(Self {
                    scope: scope.get(),
                    ..self
                })
            });
        }
        self.refresh_notifications(None);
        element::set_interval(std::time::Duration::from_millis(150), move || {
            self.refresh_notifications(None);
        });
    }

    pub(super) fn suspend_notifications(self) {
        self.notifications.suspended.set(true);
        self.clear_notifications(false);
    }

    pub(super) fn clear_notifications(self, forget: bool) {
        let n = self.notifications;
        if n.drawer
            .with_untracked(|d| d.session.is_some() || d.feedback.is_some())
        {
            n.drawer.update(|d| d.reset(None));
            n.prefs.set(Choices::default());
            n.sent.set(Subscriptions::new());
        }
        if self.overlay.get_untracked() == Some(Overlay::Notifications) {
            self.close_overlay();
        }
        if forget {
            n.prefs.set(Choices::default());
            n.notice.set(None);
        }
    }

    fn private_feed(self) -> Option<Feed> {
        #[cfg(all(feature = "host-runtime", windows))]
        return self.worker.notification_feed(
            self.state
                .with_untracked(|s| s.runtime_mode.is_service_attached()),
        );
        #[cfg(all(feature = "host-runtime", target_os = "linux"))]
        return node::linux_feed::read(self.worker);
        #[cfg(all(feature = "host-runtime", target_os = "android"))]
        {
            use crate::android_bridge::notifications;
            if notifications::notification_permission_state()
                .is_none_or(|s| s.locked || s.unsupported)
            {
                return None;
            }
            let generation = self
                .state
                .with_untracked(|s| s.android_host_generation as u64);
            let view = notifications::notification_view(generation)?;
            return Some(Feed {
                session: view.user_session,
                commands: view.effects,
                items: Some(view.items),
            });
        }
        #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
        {
            let (session, status, items) = node::web_backend::read_notifications()?;
            let ready = status.receive == Capability::Ready;
            if self.notifications.status.get_untracked() != status {
                self.notifications.status.set(status);
            }
            return ready.then_some(Feed {
                session,
                commands: Vec::new(),
                items: Some(items),
            });
        }
        #[cfg(not(any(
            all(
                feature = "host-runtime",
                any(windows, target_os = "linux", target_os = "android")
            ),
            all(target_arch = "wasm32", feature = "web-host")
        )))]
        None
    }

    fn submit_private(self, event: Event) -> bool {
        if self.notifications.suspended.get_untracked()
            || !self
                .state
                .with_untracked(|s| s.scope == self.scope && active(s))
        {
            return false;
        }
        #[cfg(all(feature = "host-runtime", windows))]
        return self.worker.submit_notification(
            self.state
                .with_untracked(|s| s.runtime_mode.is_service_attached()),
            event,
        );
        #[cfg(all(feature = "host-runtime", target_os = "linux"))]
        return node::linux_feed::submit(self.worker, event);
        #[cfg(all(feature = "host-runtime", target_os = "android"))]
        return crate::android_bridge::notifications::send_notification_event(
            self.state
                .with_untracked(|s| s.android_host_generation as u64),
            event,
        );
        #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
        return node::web_backend::submit_notification(self, event);
        #[cfg(not(any(
            all(
                feature = "host-runtime",
                any(windows, target_os = "linux", target_os = "android")
            ),
            all(target_arch = "wasm32", feature = "web-host")
        )))]
        {
            let _ = event;
            false
        }
    }

    pub(crate) fn is_muted_now(self) -> bool {
        is_muted_at(self.notifications.muted_until_ms.get(), wall_clock_now_ms())
    }

    pub(crate) fn muted_remaining_minutes(self) -> u64 {
        remaining_minutes_at(self.notifications.muted_until_ms.get(), wall_clock_now_ms())
    }

    pub(crate) fn set_muted_until_ms(self, until: Option<u64>) {
        let now = wall_clock_now_ms();
        let active_until = until.filter(|&ts| ts > now);
        self.notifications.muted_until_ms.set(active_until);
        if until.is_some()
            && active_until.is_none()
            && self.preferences.with_untracked(Option::is_some)
        {
            self.save_preference(|p| p.notif_muted_until_ms = None);
        }
    }

    pub(crate) fn toggle_mute_30m(self) {
        let now = wall_clock_now_ms();
        let currently_muted = is_muted_at(self.notifications.muted_until_ms.get_untracked(), now);
        let next = if currently_muted {
            None
        } else {
            Some(now.saturating_add(MUTE_DURATION_MS))
        };
        self.notifications.muted_until_ms.set(next);
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|p| p.notif_muted_until_ms = next);
        }
        self.refresh_notifications(None);
    }

    fn check_mute_expiry(self) -> bool {
        let now = wall_clock_now_ms();
        match self.notifications.muted_until_ms.get_untracked() {
            Some(until) if now >= until => {
                self.notifications.muted_until_ms.set(None);
                if self.preferences.with_untracked(Option::is_some) {
                    self.save_preference(|p| p.notif_muted_until_ms = None);
                }
                false
            }
            Some(_) => true,
            None => false,
        }
    }

    pub(crate) fn refresh_notifications(self, command: Option<Command>) {
        let scope = self.state.with_untracked(|s| s.scope);
        let ui = Self { scope, ..self };
        let muted_now = ui.check_mute_expiry();
        let n = ui.notifications;
        if n.suspended.get_untracked() || !ui.state.with_untracked(active) {
            ui.clear_notifications(false);
            return;
        }
        #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
        {
            let status = ui.state.with_untracked(|s| s.notifications.clone());
            let suspended = status.receive == Capability::Suspended;
            if n.status.get_untracked() != status {
                n.status.set(status);
            }
            // Windows standalone must poll the console to attach again.
            #[cfg(windows)]
            let suspended = suspended
                && ui
                    .state
                    .with_untracked(|s| s.runtime_mode.is_service_attached());
            if suspended {
                ui.clear_notifications(false);
                return;
            }
        }
        let Some(feed) = ui.private_feed() else {
            if n.drawer.with_untracked(|d| d.session.is_some()) {
                ui.clear_notifications(false);
            }
            return;
        };
        let now = now_ms();
        let mut drawer = n.drawer.get_untracked();
        if drawer.session != Some(feed.session) {
            if drawer.session.is_some() {
                n.prefs.set(Choices::default());
            }
            drawer.reset(Some(feed.session));
            n.sent.set(Subscriptions::new());
            n.notice.set(None);
        }
        let desired = ui.sync_preferences(feed.session, muted_now);
        let target = drawer.apply_feed(feed, command, now);
        drawer.expire(now);
        let prefs = n.prefs.get_untracked();
        let mut muted = Vec::new();
        drawer.cards.retain_mut(|c| {
            let peer = c.item.origin_device_id;
            let Some(receive) = desired.get(&(peer, false)) else {
                return false;
            };
            if !receive.should_present(&c.item.card) {
                muted.push(key(&c.item));
                return true;
            }
            if n.preview.get_untracked() == Preview::Never {
                c.item.card.title = None;
                c.item.card.preview = None;
            }
            c.item.card.actions.retain(|a| match a.kind {
                Kind::Dismiss => prefs.dismiss,
                Kind::Reply => prefs.reply,
            });
            true
        });
        for id in muted {
            drawer.submit_intent(id, Intent::HideLocal, now, |event| ui.submit_private(event));
            drawer.cards.retain(|c| key(&c.item) != id);
        }
        if n.drawer.with_untracked(|old| *old != drawer) {
            n.drawer.set(drawer);
        }
        if let Some(target) = target {
            ui.follow_notification(target);
        }
    }

    fn sync_preferences(self, user_session: Counter, muted: bool) -> Subscriptions {
        let n = self.notifications;
        let prefs = n.prefs.get_untracked();
        let desired = self.state.with_untracked(|s| {
            prefs.subscriptions_with_mute(s, user_session, n.preview.get_untracked(), muted)
        });
        let previous = n.sent.get_untracked();
        #[cfg(feature = "host-runtime")]
        if let Some(error) = desired
            .values()
            .find_map(|value| validate_notification_filters(value).err())
        {
            n.notice.set(Some(filter_error_text(error)));
            return previous;
        }
        if previous == desired {
            return desired;
        }
        let mut applied = previous.clone();
        let mut failed = false;
        // Retire old choices first. Never resend an intent on a new lease.
        for &(peer, provide) in previous
            .keys()
            .filter(|k| !desired.contains_key(*k))
            .chain(desired.keys())
        {
            let key = (peer, provide);
            if previous.get(&key) == desired.get(&key) {
                continue;
            }
            let preferences = desired.get(&key).cloned().unwrap_or_default();
            if !self.submit_private(Event::Preferences {
                user_session,
                peer,
                direction: if provide {
                    Direction::Provide
                } else {
                    Direction::Receive
                },
                preferences: preferences.clone(),
            }) {
                failed = true;
            } else if preferences.enabled {
                applied.insert(key, preferences);
            } else {
                applied.remove(&key);
            }
        }
        if applied != previous {
            n.sent.set(applied);
        }
        let notice = failed.then_some("未能应用通知设置，请检查设备授权和连接。");
        if n.notice.get_untracked() != notice {
            n.notice.set(notice);
        }
        desired
    }

    fn notification_intent(self, id: Key, intent: Intent) {
        let n = self.notifications;
        if !self
            .state
            .with_untracked(|s| s.scope == self.scope && member(s, id.0).is_some())
        {
            return;
        }
        let mut drawer = n.drawer.get_untracked();
        drawer.submit_intent(id, intent, now_ms(), |event| self.submit_private(event));
        n.drawer.set(drawer);
    }

    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    pub(crate) fn browser_outcome(self, session: Counter, id: Key, outcome: Outcome) {
        if self
            .state
            .with_untracked(|s| s.scope == self.scope && active(s))
        {
            self.notifications.drawer.update(|d| {
                if d.session == Some(session)
                    && d.cards.iter().any(|c| key(&c.item) == id)
                    && d.feedback == Some(SUBMITTED)
                    && !d.pending.values().any(|(pending, _)| *pending == id)
                {
                    d.feedback = Some(outcome_text(outcome));
                }
            });
        }
    }

    pub(super) fn follow_notification(self, target: Target) {
        let Some((device, input_intent)) = self.state.with_untracked(|s| {
            destination(s, target).map(|(device, intent)| (device.clone(), intent))
        }) else {
            return;
        };
        // Keep the device options sheet (or Win11 inline inspector) behind the viewer, including when opening fails.
        if self.skin() == crate::theme_v4::PlatformSkin::FluentWin11 {
            element::batch(|| {
                self.close_overlay();
                self.navigate(crate::Route::Devices);
                self.inspector_subpage
                    .set(crate::InspectorSubpage::Main);
                self.selected_inspector_peer.set(Some(device.id.clone()));
            });
        } else {
            self.overlay.set(Some(Overlay::DeviceSheet {
                id: device.id.clone(),
                governance: false,
            }));
        }
        if input_intent != Some(ViewerInputIntent::ViewOnly) {
            return;
        }
        #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
        self.send(Action::Web(
            "desktopOpenViewOnly",
            serde_json::json!(device.id),
        ));
        #[cfg(all(windows, feature = "host-runtime"))]
        if let Ok(peer) = device.id.parse() {
            self.send(Action::DesktopStream(
                crate::desktop_stream::Action::OpenViewOnly(peer),
            ));
        }
        #[cfg(all(target_os = "android", feature = "host-runtime"))]
        {
            let label = devices_v3::device_name(&device);
            let task = crate::android_bridge::runtime().spawn(
                node::backend::open_android_notification_viewer(device.id, label),
            );
            let message = self.message;
            spawn(async move {
                match task.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let _ = message.try_set(error);
                    }
                    Err(_) => {
                        let _ = message.try_set("仅观看会话已中断。".into());
                    }
                }
            });
        }
    }
}

#[cfg(any(windows, target_os = "android", test))]
pub(super) fn native_view_only_available(s: &Snapshot, peer: NodeId) -> bool {
    member(s, peer).is_some_and(|device| {
        devices_v3::remote_action_available(s, device, AclService::DesktopStream)
    })
}

pub(super) fn destination(
    s: &Snapshot,
    target: Target,
) -> Option<(&node::Device, Option<ViewerInputIntent>)> {
    let (peer, requested) = match target {
        Target::OpenDesktopStreamViewOnly { origin_device_id } => (origin_device_id, true),
        Target::OpenDeviceDetail { origin_device_id } => (origin_device_id, false),
    };
    let device = member(s, peer)?;
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    let allowed = crate::web_host::unavailable(s, &device.id, "desktop_stream").is_none()
        && !s.web["desktop"]["unavailable"].is_string()
        && s.web["desktop"]["peer"]
            .as_str()
            .is_none_or(|id| id == device.id);
    #[cfg(all(
        not(all(target_arch = "wasm32", feature = "web-host")),
        any(
            test,
            all(feature = "host-runtime", any(windows, target_os = "android"))
        )
    ))]
    let allowed = native_view_only_available(s, peer);
    #[cfg(not(any(
        all(target_arch = "wasm32", feature = "web-host"),
        test,
        all(feature = "host-runtime", any(windows, target_os = "android"))
    )))]
    let allowed = false;
    Some((
        device,
        (requested && allowed).then_some(ViewerInputIntent::ViewOnly),
    ))
}

fn caption(label: impl Into<String>, p: UiPalette) -> Text {
    text(label.into()).text_size(px(12.0)).text_color(p.text_2)
}

fn setting(
    label: &'static str,
    checked: impl Fn() -> bool + 'static,
    change: impl Fn(bool) + 'static,
    p: UiPalette,
) -> View {
    ui_kit::row_item(p, false)
        .child(text(label))
        .child(service_switch(
            Some(SharedString::from(label)),
            checked,
            false,
            change,
            p,
        ))
}

fn capability(state: Capability) -> &'static str {
    match state {
        Capability::Unsupported => "不支持",
        Capability::PermissionRequired => "待授权",
        Capability::Denied => "已拒绝",
        Capability::Detached => "未连接",
        Capability::Suspended => "已暂停",
        Capability::Ready => "可用",
    }
}

impl Ui {
    pub(super) fn notification_badge_count(self) -> usize {
        self.notifications.drawer.with(Drawer::len)
    }

    pub(super) fn restore_notification_prefs(self, dismiss: bool, reply: bool) {
        self.notifications.prefs.update(|p| {
            p.dismiss = dismiss;
            p.reply = reply;
        });
    }

    pub(super) fn notification_bar(self, p: UiPalette) -> View {
        let count = computed(move || self.notifications.drawer.with(Drawer::len));
        view()
            .flex_row()
            .justify_end()
            .flex_shrink_0()
            .px(px(14.0))
            .py(px(4.0))
            .child(
                nsh_base::button()
                    .accessibility_label(Some(SharedString::from("通知中心")))
                    .on_press(move || self.overlay.set(Some(Overlay::Notifications)))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(10.0))
                    .min_h(px(ui_kit::control_height(30.0)))
                    .rounded_full()
                    .bg(p.bg_card)
                    .hover(|s| s.bg(p.bg_hover))
                    .child(text("通知").text_size(px(13.0)).text_color(p.text_1))
                    .child(when(
                        move || count.get() > 0,
                        move || {
                            view()
                                .min_w(px(18.0))
                                .h(px(18.0))
                                .px(px(5.0))
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(p.red)
                                .child(
                                    text(move || count.get().to_string())
                                        .text_size(px(11.0))
                                        .text_color(p.on_red),
                                )
                        },
                    )),
            )
    }

    pub(super) fn notification_drawer(self, p: UiPalette) -> AnyElement {
        let n = self.notifications;
        let cards = computed(move || n.drawer.with(|d| d.cards.clone()));
        ui_kit::modal_backdrop_card("通知中心", move || self.close_overlay(), p)
            .child(dynamic(move || {
                n.drawer.with(|d| d.feedback.map(|msg| caption(msg, p)))
            }))
            .child(when(
                move || cards.with(Vec::is_empty),
                move || {
                    dynamic(move || {
                        if n.drawer.with(|d| d.session.is_none()) {
                            ui_kit::empty_state(
                                "通知未连接",
                                "请在设置中检查系统权限和接收状态。",
                                p,
                            )
                        } else {
                            ui_kit::empty_state(
                                "暂无通知",
                                "在设备详情中选择要接收通知的设备。只显示新通知。",
                                p,
                            )
                        }
                    })
                },
            ))
            .child(each(
                cards,
                |card| {
                    let (peer, epoch, item, revision) = key(&card.item);
                    (peer, epoch, item, revision.0)
                },
                move |row, _| self.notification_card(row, p),
            ))
            .child(action_button_sm(
                "通知设置",
                ButtonVariant::Ghost,
                p,
                move || {
                    self.overlay
                        .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)))
                },
            ))
            .into_element()
    }

    fn notification_card(self, row: ReadSignal<Card>, p: UiPalette) -> View {
        let id = row.with_untracked(|c| key(&c.item));
        let age = signal(now_ms());
        element::set_interval(std::time::Duration::from_secs(30), move || {
            age.set(now_ms())
        });
        let dismiss = computed(move || row.with(|c| c.token(Kind::Dismiss)));
        let reply = computed(move || row.with(|c| c.token(Kind::Reply)));
        ui_kit::card(p)
            .child(
                nsh_base::button()
                    .w_full()
                    .flex_col()
                    .items_start()
                    .gap(px(5.0))
                    .on_press(move || self.notification_intent(id, Intent::Click))
                    .child(
                        button_row()
                            .justify_between()
                            .w_full()
                            .child(
                                text(move || {
                                    self.state.with(|s| {
                                        member(s, id.0)
                                            .map(devices_v3::device_name)
                                            .unwrap_or_default()
                                    })
                                })
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent),
                            )
                            .child(
                                text(move || {
                                    let minutes =
                                        age.get().saturating_sub(row.with(|c| c.received)) / 60_000;
                                    if minutes == 0 {
                                        "刚刚".to_owned()
                                    } else {
                                        format!("{minutes} 分钟前")
                                    }
                                })
                                .text_color(p.text_3)
                                .text_size(px(12.0)),
                            ),
                    )
                    .child(
                        text(move || row.with(|c| c.item.card.app_name.clone()))
                            .text_color(p.text_2),
                    )
                    .child(dynamic(move || {
                        row.with(|c| {
                            c.item.card.title.clone().map(|title| {
                                text(title)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1)
                            })
                        })
                    }))
                    .child(
                        text(move || {
                            row.with(|c| {
                                c.item.card.preview.clone().unwrap_or_else(|| {
                                    if c.item.card.title.is_some() {
                                        String::new()
                                    } else {
                                        "收到一条通知".into()
                                    }
                                })
                            })
                        })
                        .text_color(p.text_1),
                    ),
            )
            .child(
                button_row()
                    .child(action_button_xs(
                        "仅在这里隐藏",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            self.notification_intent(id, Intent::HideLocal);
                        },
                    ))
                    .child(action_button_xs(
                        "按名称隐藏",
                        ButtonVariant::Ghost,
                        p,
                        move || {
                            let app = row.with_untracked(|c| c.item.card.app_name.clone());
                            let mut prefs = self.notifications.prefs.get_untracked();
                            if !prefs.hide_name(id.0, app) {
                                self.notifications.drawer.update(|d| {
                                    d.feedback = Some("隐藏列表已满，请在设备详情中取消部分隐藏。")
                                });
                                return;
                            }
                            self.notifications.prefs.set(prefs);
                            self.refresh_notifications(None);
                        },
                    ))
                    .child(caption("仅本机隐藏此设备上所有同名 App 的通知。", p))
                    .child(when(
                        move || dismiss.get().is_some(),
                        move || {
                            action_button_xs(
                                "在来源设备清除",
                                ButtonVariant::Danger,
                                p,
                                move || {
                                    if let Some(action_id) = dismiss.get_untracked() {
                                        self.notification_intent(
                                            id,
                                            Intent::Act {
                                                action_id,
                                                action: CardAction::Dismiss,
                                            },
                                        );
                                    }
                                },
                            )
                        },
                    )),
            )
            .child(when(
                move || reply.get().is_some(),
                move || {
                    let draft = signal(String::new());
                    view()
                        .flex_col()
                        .gap(px(6.0))
                        .child(text_field("快捷回复", "输入回复内容", draft, p))
                        .child(
                            action_button_sm("发送", ButtonVariant::Primary, p, move || {
                                if let Some(action_id) = reply.get_untracked() {
                                    let text = draft.get_untracked();
                                    draft.set(String::new());
                                    self.notification_intent(
                                        id,
                                        Intent::Act {
                                            action_id,
                                            action: CardAction::Reply { text },
                                        },
                                    );
                                }
                            })
                            .self_end()
                            .disabled(move || {
                                draft.with(|s| s.trim().is_empty() || s.len() > 1024)
                            }),
                        )
                },
            ))
    }

    fn change_notifications(self, change: impl FnOnce(&mut Choices)) {
        let mut prefs = self.notifications.prefs.get_untracked();
        change(&mut prefs);
        self.notifications.prefs.set(prefs);
        self.refresh_notifications(None);
    }

    pub(super) fn notification_device(self, id: &str, p: UiPalette) -> AnyElement {
        let Ok(peer) = id.parse::<NodeId>() else {
            return view().into_element();
        };
        let n = self.notifications;
        when(
            move || self.state.with(|s| member(s, peer).is_some()),
            move || {
                ui_kit::card(p)
                    .child(
                        button_row()
                            .justify_between()
                            .child(text("通知同步").font_weight(FontWeight::SEMIBOLD))
                            .child(action_button_sm(
                                "查看通知",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    self.overlay.set(Some(Overlay::Notifications));
                                },
                            )),
                    )
                    .child(setting(
                        "接收此设备的通知",
                        move || n.prefs.with(|v| v.peers.contains(&peer)),
                        move |enabled| {
                            self.change_notifications(|v| {
                                if enabled {
                                    v.peers.insert(peer);
                                    v.receive = true;
                                } else {
                                    v.peers.remove(&peer);
                                }
                            })
                        },
                        p,
                    ))
                    .child(dynamic(move || {
                        let detail = self.state.with(|s| {
                            #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
                            return crate::web_host::unavailable(
                                s,
                                &peer.to_string(),
                                "notifications",
                            );
                            #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
                            {
                                let row = s
                                    .host_features
                                    .as_ref()?
                                    .remote_acl
                                    .as_ref()?
                                    .services
                                    .iter()
                                    .find(|r| {
                                        r.provider == peer && r.service == AclService::Notifications
                                    })?;
                                if !row.allowed {
                                    Some("请在来源设备上授权本机。")
                                } else if row.enabled != Some(true) || row.supported != Some(true) {
                                    Some("来源设备尚未开启共享或采集不可用。")
                                } else {
                                    None
                                }
                            }
                        });
                        detail.map(|msg| caption(msg, p))
                    }))
                    .child(dynamic(move || n.notice.get().map(|msg| caption(msg, p))))
                    .child(dynamic(move || {
                        let mut list = view().flex_col().gap(px(4.0));
                        for (_, app) in n
                            .prefs
                            .get()
                            .muted
                            .into_iter()
                            .filter(|(id, _)| *id == peer)
                        {
                            list = list.child(action_button_sm(
                                format!("取消按名称隐藏 · {app}"),
                                ButtonVariant::Ghost,
                                p,
                                move || {
                                    self.change_notifications(|v| {
                                        v.muted.remove(&(peer, app.clone()));
                                    });
                                },
                            ));
                        }
                        list
                    }))
            },
        )
        .into_element()
    }

    /// Deduplicated controls for `daily_sheets_v4::render_notif_sheet` (`NotifSheetPage::Root`):
    /// only renders host channel/provide controls, provider app blocklist, and receiver hidden-app
    /// list (never duplicates mute, preview policy, dismiss, or reply controls).
    pub(crate) fn notification_app_and_provider_controls(self, p: UiPalette) -> AnyElement {
        let n = self.notifications;
        let provider_card = ui_kit::apple_group_card(p).child(
            ui_kit::apple_list_row(p, false)
                .flex_col()
                .items_stretch()
                .gap(px(6.0))
                .child(
                    text(move || {
                        n.status.with(|s| {
                            format!(
                                "接收：{} · 系统提示：{}",
                                capability(s.receive),
                                capability(s.popup)
                            )
                        })
                    })
                    .text_color(p.text_2)
                    .text_size(px(12.5)),
                )
                .child(dynamic(move || {
                    self.notification_capabilities(n.status.get(), p)
                }))
                .child(dynamic(move || n.notice.get().map(|msg| caption(msg, p)))),
        );
        #[cfg(all(feature = "host-runtime", target_os = "linux"))]
        let provider_card = {
            let enabled = signal(node::linux_feed::monitoring());
            provider_card.child(
                ui_kit::apple_list_row(p, true)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("允许本次运行监听本机应用通知")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(ui_kit::ios_switch(
                        Some(SharedString::from("允许本次运行监听本机应用通知")),
                        move || enabled.get(),
                        false,
                        false,
                        move |value| {
                            node::linux_feed::set_monitoring(value);
                            enabled.set(value);
                            self.clear_notifications(false);
                        },
                        p,
                    )),
            )
        };
        #[cfg(feature = "host-runtime")]
        let provider_card = provider_card.child(when(
            move || n.status.with(|s| s.capture == Capability::Ready),
            move || {
                view()
                    .flex_col()
                    .w_full()
                    .child(
                        ui_kit::apple_list_row(p, true)
                            .child(
                                view()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(
                                        text("本次会话对外分享本机通知")
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1),
                                    )
                                    .child(
                                        text("向已授权的成员设备转发本机应用通知")
                                            .text_size(px(11.5))
                                            .text_color(p.text_3),
                                    ),
                            )
                            .child(ui_kit::ios_switch(
                                Some(SharedString::from("本次会话对外分享本机通知")),
                                move || n.prefs.with(|v| v.provide.is_some()),
                                false,
                                false,
                                move |enabled| {
                                    let session = n.drawer.with_untracked(|d| d.session);
                                    if enabled && session.is_none() {
                                        n.notice
                                            .set(Some("请等待本机通知通道就绪后再开启共享。"));
                                        return;
                                    }
                                    self.change_notifications(|v| {
                                        v.provide = if enabled { session } else { None };
                                    });
                                },
                                p,
                            )),
                    )
                    .child(
                        ui_kit::apple_list_row(p, true)
                            .flex_col()
                            .items_stretch()
                            .child(self.notification_app_filter_body(p)),
                    )
            },
        ));

        let hidden_card = ui_kit::apple_group_card(p).child(dynamic(move || {
            let hidden: Vec<(NodeId, String)> = n.prefs.get().muted.into_iter().collect();
            if hidden.is_empty() {
                return ui_kit::apple_list_row(p, false)
                    .child(caption(
                        "暂无按应用名隐藏的远端通知；可在通知卡片上点击「按名称隐藏」添加。",
                        p,
                    ))
                    .into_element();
            }
            let mut list = view().flex_col().w_full();
            for (idx, (peer, app)) in hidden.into_iter().enumerate() {
                let peer_name = self
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &peer.to_string()));
                let app_remove = app.clone();
                list = list.child(
                    ui_kit::apple_list_row(p, idx > 0)
                        .child(
                            view()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    text(app)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text(format!("来自 {peer_name} · 仅本机本次会话隐藏"))
                                        .text_size(px(11.5))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(action_button_xs(
                            "取消隐藏",
                            ButtonVariant::Ghost,
                            p,
                            move || {
                                self.change_notifications(|v| {
                                    v.muted.remove(&(peer, app_remove.clone()));
                                });
                            },
                        )),
                );
            }
            list.into_element()
        }));

        view()
            .flex_col()
            .gap(px(12.0))
            .w_full()
            .child(
                view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        text("本机分享与来源屏蔽")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_2),
                    )
                    .child(provider_card),
            )
            .child(
                view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        text("接收端按应用名隐藏")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_2),
                    )
                    .child(hidden_card),
            )
            .into_element()
    }

    pub(super) fn notification_settings(self, p: UiPalette) -> View {
        let n = self.notifications;
        let mut preview = ui_kit::segmented_bar(p);
        for (policy, label) in [
            (Preview::Always, "始终"),
            (Preview::WhenUnlocked, "解锁时"),
            (Preview::Never, "从不"),
        ] {
            preview = preview.child(dynamic(move || {
                ui_kit::tab_button(
                    label,
                    n.preview.get() == policy,
                    None,
                    move || {
                        n.preview.set(policy);
                        self.refresh_notifications(None);
                        if self.preferences.with_untracked(Option::is_some) {
                            self.save_preference(|prefs| prefs.notification_preview = policy);
                        }
                    },
                    p,
                )
            }));
        }
        let rows = ui_kit::row_list(p)
            .child(setting(
                "接收通知",
                move || n.prefs.with(|v| v.receive),
                move |enabled| self.change_notifications(|v| v.receive = enabled),
                p,
            ))
            .child(
                ui_kit::row_item(p, true)
                    .child(text("显示预览"))
                    .child(preview),
            )
            .child(setting(
                "双向清除",
                move || n.prefs.with(|v| v.dismiss),
                move |enabled| {
                    self.change_notifications(|v| v.dismiss = enabled);
                    if self.preferences.with_untracked(Option::is_some) {
                        self.save_preference(|prefs| prefs.notif_allow_dismiss = enabled);
                    }
                },
                p,
            ))
            .child(setting(
                "快捷回复",
                move || n.prefs.with(|v| v.reply),
                move |enabled| {
                    self.change_notifications(|v| v.reply = enabled);
                    if self.preferences.with_untracked(Option::is_some) {
                        self.save_preference(|prefs| prefs.notif_allow_reply = enabled);
                    }
                },
                p,
            ));
        #[cfg(all(feature = "host-runtime", target_os = "linux"))]
        let rows = {
            let enabled = signal(node::linux_feed::monitoring());
            rows.child(setting(
                "允许本次运行监听本机应用通知",
                move || enabled.get(),
                move |value| {
                    node::linux_feed::set_monitoring(value);
                    enabled.set(value);
                    self.clear_notifications(false);
                },
                p,
            ))
        };
        let rows = rows.child(
            ui_kit::row_item(p, false)
                .flex_col()
                .items_start()
                .child(
                    text(move || {
                        n.status.with(|s| {
                            format!(
                                "接收：{} · 系统提示：{}",
                                capability(s.receive),
                                capability(s.popup)
                            )
                        })
                    })
                    .text_color(p.text_2)
                    .text_size(px(12.5)),
                )
                .child(dynamic(move || {
                    self.notification_capabilities(n.status.get(), p)
                }))
                .child(caption(
                    "在设备详情中选择接收来源。清除和回复需双方允许。共享、接收、操作和按名称隐藏仅在本次会话生效。",
                    p,
                ))
                .child(dynamic(move || n.notice.get().map(|msg| caption(msg, p)))),
        );
        #[cfg(feature = "host-runtime")]
        let rows = rows.child(when(
            move || n.status.with(|s| s.capture == Capability::Ready),
            move || {
                view()
                    .flex_col()
                    .child(setting(
                        "本次会话向已授权的设备共享本机通知",
                        move || n.prefs.with(|v| v.provide.is_some()),
                        move |enabled| {
                            let session = n.drawer.with_untracked(|d| d.session);
                            if enabled && session.is_none() {
                                n.notice.set(Some("请等待本机通知通道就绪后再开启共享。"));
                                return;
                            }
                            self.change_notifications(|v| {
                                v.provide = if enabled { session } else { None };
                            });
                        },
                        p,
                    ))
                    .child(self.notification_app_filter(p))
            },
        ));
        view()
            .flex_col()
            .gap(px(8.0))
            .child(ui_kit::section_block_header("通知同步", p))
            .child(rows)
    }

    fn notification_capabilities(self, status: Status, p: UiPalette) -> View {
        let column = view().flex_col().gap(px(6.0));
        #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
        return column.child(caption("浏览器仅支持接收", p)).child(
            (status.popup == Capability::PermissionRequired).then(|| {
                action_button_sm(
                    "允许浏览器通知",
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        let _ = node::web_backend::request_permission();
                    },
                )
            }),
        );
        #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
        {
            let column = column.child(caption(
                format!(
                    "共享本机通知：{} · 系统采集：{}",
                    if status.enabled {
                        "已开启"
                    } else {
                        "已关闭"
                    },
                    capability(status.capture)
                ),
                p,
            ));
            #[cfg(target_os = "android")]
            if matches!(
                status.capture,
                Capability::PermissionRequired | Capability::Denied
            ) {
                return column
                    .child(caption(
                        "在系统的「通知访问权限」中允许 MioCube 读取通知。",
                        p,
                    ))
                    .child(action_button_sm(
                        "打开通知访问设置",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            if !crate::android_bridge::notifications::open_listener_settings() {
                                self.notifications
                                    .notice
                                    .set(Some("请在系统设置中手动打开通知访问权限。"));
                            }
                        },
                    ));
            }
            if status.capture == Capability::Unsupported && status.receive == Capability::Ready {
                return column.child(caption("当前系统支持接收与互动，本机系统采集受平台限制", p));
            }
            column
        }
    }

    #[cfg(feature = "host-runtime")]
    fn notification_app_filter(self, p: UiPalette) -> View {
        ui_kit::row_item(p, false)
            .flex_col()
            .items_start()
            .child(self.notification_app_filter_body(p))
    }

    #[cfg(feature = "host-runtime")]
    fn notification_app_filter_body(self, p: UiPalette) -> View {
        let n = self.notifications;
        let entry = signal(String::new());
        view()
            .flex_col()
            .items_start()
            .gap(px(8.0))
            .w_full()
            .child(text_field(
                "不共享这些 App 的通知",
                "本机 App 标识（如包名）",
                entry,
                p,
            ))
            .child(action_button_sm(
                "关闭此 App 同步",
                ButtonVariant::Secondary,
                p,
                move || {
                    let mut choices = n.prefs.get_untracked();
                    if let Err(error) = choices.add_blocked_app(entry.get_untracked()) {
                        n.notice.set(Some(filter_error_text(error)));
                        return;
                    }
                    n.notice.set(None);
                    n.prefs.set(choices);
                    self.refresh_notifications(None);
                    entry.set(String::new());
                },
            ))
            .child(dynamic(move || {
                let mut row = button_row();
                for app in n.prefs.get().blocked {
                    row = row.child(action_button_xs(
                        format!("恢复 · {app}"),
                        ButtonVariant::Ghost,
                        p,
                        move || {
                            self.change_notifications(|v| {
                                v.blocked.remove(&app);
                            });
                        },
                    ));
                }
                row
            }))
    }
}

#[cfg(feature = "host-runtime")]
fn filter_error_text(error: NotificationFilterError) -> &'static str {
    match error {
        NotificationFilterError::TooManyEntries | NotificationFilterError::TooManyBytes => {
            "App 筛选清单已达上限，请先移除一项。"
        }
        NotificationFilterError::InvalidBlockedApp(_)
        | NotificationFilterError::InvalidAllowedApp(_) => {
            "App 标识无效，请检查空格、不可见字符和长度。"
        }
        NotificationFilterError::InvalidHiddenAppName(_) => "App 显示名称无效，未更新隐藏清单。",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn provision_requires_this_session_and_hidden_names_are_receive_only() {
        let first = NodeId::from_bytes([1; 32]);
        let second = NodeId::from_bytes([2; 32]);
        let peers = [first, second];
        let s = Snapshot {
            stage: crate::Stage::Ready,
            notifications: Status {
                enabled: true,
                capture: Capability::Ready,
                ..Default::default()
            },
            devices: peers
                .map(|peer| node::Device {
                    id: peer.to_string(),
                    display_name: None,
                    own: false,
                    administrator: false,
                })
                .into(),
            host_features: Some(node::HostFeaturesSnapshot {
                local_acl: Some(node::LocalAclSnapshot {
                    provider: NodeId::from_bytes([3; 32]),
                    services: vec![node::AclServiceSummary {
                        service: AclService::Notifications,
                        enabled: true,
                        supported: true,
                        active: None,
                        members_default_allow: false,
                        peer_rules: [(first, true), (second, false)].into(),
                    }],
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut choices = Choices {
            receive: true,
            peers: peers.into(),
            blocked: ["mail.example".to_owned()].into(),
            ..Default::default()
        };
        assert!(choices.hide_name(first, "App".into()));
        let initial = choices.subscriptions(&s, Counter(1), Preview::Never);
        assert_eq!(initial.len(), 2);
        assert_eq!(initial[&(first, false)].hidden_app_names, ["App"]);
        assert!(initial[&(second, false)].hidden_app_names.is_empty());
        choices.provide = Some(Counter(1));
        let current = choices.subscriptions(&s, Counter(1), Preview::Never);
        let outgoing = &current[&(first, true)];
        assert_eq!(outgoing.preview, Preview::Never);
        assert_eq!(outgoing.app_blocklist, ["mail.example"]);
        assert!(outgoing.hidden_app_names.is_empty());
        assert!(!current.contains_key(&(second, true)));
        assert!(choices.subscriptions(&s, Counter(2), Preview::Never) == initial);
        let mut off = s;
        off.notifications.enabled = false;
        assert!(choices.subscriptions(&off, Counter(1), Preview::Never) == initial);
    }

    #[cfg(feature = "host-runtime")]
    #[test]
    fn app_filter_does_not_store_invalid_input_or_a_partially_valid_candidate() {
        let mut choices = Choices::default();
        choices.add_blocked_app("org.example.mail".into()).unwrap();
        for invalid in ["org.\u{200b}chat", " org.example.chat", ""] {
            assert!(matches!(
                choices.add_blocked_app(invalid.into()),
                Err(NotificationFilterError::InvalidBlockedApp(_))
            ));
        }
        assert_eq!(
            choices.blocked,
            BTreeSet::from(["org.example.mail".to_owned()])
        );
        choices.blocked.clear();
        for i in 0..32 {
            choices
                .add_blocked_app(format!("{i:02}.{}", "x".repeat(253)))
                .unwrap();
        }
        let previous = choices.blocked.clone();
        assert_eq!(
            choices.add_blocked_app("org.example.chat".into()),
            Err(NotificationFilterError::TooManyBytes)
        );
        assert_eq!(choices.blocked, previous);
    }

    #[test]
    fn delayed_page_commands_cannot_navigate_or_settle_a_new_user() {
        let mut drawer = Drawer::default();
        drawer.reset(Some(Counter(2)));
        let peer = NodeId::from_bytes([1; 32]);
        let epoch = Id([2; 16]);
        let request_id = Id([3; 16]);
        let user_session = Counter(1);
        for command in [
            Command::Navigate {
                user_session,
                target: Target::resolve(peer, true),
            },
            Command::Pending {
                user_session,
                origin_device_id: peer,
                epoch,
                item_id: Id([4; 16]),
                revision: Counter(1),
                request_id,
            },
            Command::Result {
                user_session,
                origin_device_id: peer,
                epoch,
                request_id,
                outcome: Outcome::Unknown,
            },
        ] {
            assert!(drawer.apply(command, 10).is_none());
        }
        assert!(drawer.pending.is_empty() && drawer.feedback.is_none());
    }

    #[test]
    fn timed_mute_helpers_and_receive_suppression() {
        let now = 1_700_000_000_000u64;
        assert!(!is_muted_at(None, now));
        assert_eq!(remaining_minutes_at(None, now), 0);
        assert!(!is_muted_at(Some(now), now));
        assert_eq!(remaining_minutes_at(Some(now), now), 0);
        assert!(!is_muted_at(Some(now - 1), now));
        assert_eq!(remaining_minutes_at(Some(now - 1), now), 0);

        assert!(is_muted_at(Some(now + 1), now));
        assert_eq!(remaining_minutes_at(Some(now + 1), now), 1);
        assert_eq!(remaining_minutes_at(Some(now + 60_000), now), 1);
        assert_eq!(remaining_minutes_at(Some(now + 60_001), now), 2);
        assert_eq!(remaining_minutes_at(Some(now + MUTE_DURATION_MS), now), 30);

        #[cfg(not(target_arch = "wasm32"))]
        {
            let peer = NodeId::from_bytes([9; 32]);
            let s = Snapshot {
                stage: crate::Stage::Ready,
                notifications: Status {
                    enabled: true,
                    capture: Capability::Ready,
                    ..Default::default()
                },
                devices: vec![node::Device {
                    id: peer.to_string(),
                    display_name: None,
                    own: false,
                    administrator: false,
                }],
                host_features: Some(node::HostFeaturesSnapshot {
                    local_acl: Some(node::LocalAclSnapshot {
                        provider: NodeId::from_bytes([8; 32]),
                        services: vec![node::AclServiceSummary {
                            service: AclService::Notifications,
                            enabled: true,
                            supported: true,
                            active: None,
                            members_default_allow: false,
                            peer_rules: [(peer, true)].into(),
                        }],
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let choices = Choices {
                provide: Some(Counter(1)),
                receive: true,
                peers: [peer].into(),
                ..Default::default()
            };
            let muted = choices.subscriptions_with_mute(&s, Counter(1), Preview::Always, true);
            assert!(!muted.contains_key(&(peer, false)));
            assert!(muted.contains_key(&(peer, true)));

            let unmuted = choices.subscriptions_with_mute(&s, Counter(1), Preview::Always, false);
            assert!(unmuted.contains_key(&(peer, false)));
            assert!(unmuted.contains_key(&(peer, true)));
        }
    }
}

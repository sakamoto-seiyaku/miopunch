//! Real admitted member sessions. The private OS boundary is the only fixture.
use super::revocation_teardown::{
    admitted_peer, enable_notification_click_target, new_owner, wait_for,
};
use crate::common::{grant_member_service, spawn_local_relay_config};
use miocube_native::{
    native_client::NativeClient,
    native_notifications::{NotificationBridgeHandle as Bridge, NotificationReceipts, Suspension},
    service_policy::{self, GuestInvitation, Service, ServiceRule},
};
use miocube_types::{
    NodeId,
    notifications::{
        NotificationAction as Action, NotificationActionKind as Kind,
        NotificationActionOutcomeDto as Outcome, NotificationCapabilityState as Capability,
        NotificationClickTarget as Target, NotificationCounter as N,
        NotificationDirection as Direction, NotificationFeedItemDto as Item,
        NotificationHostCommand as Command, NotificationHostEvent as Event, NotificationId,
        NotificationIntent as Intent, NotificationInvocation,
        NotificationInvocationDecision as Decision, NotificationPostDto,
        NotificationPreferencesDto, NotificationPreviewPolicy as Preview, NotificationSourceKind,
    },
};
use std::{io, net::Ipv4Addr, time::Duration};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

fn id(client: &NativeClient) -> NodeId {
    NodeId::from_bytes(*client.address().id.as_bytes())
}

pub(super) fn attach(client: &NativeClient) -> Bridge {
    client.notifications().set_capabilities(
        Capability::Ready,
        Capability::Ready,
        Capability::Ready,
    );
    client.notifications().attach_bridge()
}

async fn preferences(bridge: &Bridge, peer: &NativeClient, direction: Direction, preview: Preview) {
    bridge
        .events
        .send(Event::Preferences {
            user_session: bridge.user_session,
            peer: id(peer),
            direction,
            preferences: NotificationPreferencesDto {
                enabled: true,
                preview,
                allow_dismiss: true,
                allow_reply: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
}

pub(super) async fn subscribe(a: &NativeClient, b: &NativeClient, source: &Bridge, sink: &Bridge) {
    preferences(source, b, Direction::Provide, Preview::Always).await;
    preferences(sink, a, Direction::Receive, Preview::Always).await;
    b.sync_services(a.address()).await.unwrap();
    wait_for(WAIT, "notification subscription", || {
        a.notification_status().active_subscriptions == 1
            && b.notification_status().active_subscriptions == 1
    })
    .await;
}

pub(super) async fn post(source: &Bridge, lifetime: u64, revision: u64, text: &str) {
    publish(source, lifetime, revision, text, false, "org.example.chat").await;
}

async fn publish(
    source: &Bridge,
    lifetime: u64,
    revision: u64,
    text: &str,
    sensitive: bool,
    app: &str,
) {
    source
        .events
        .send(Event::Post {
            user_session: source.user_session,
            post: NotificationPostDto {
                lifetime: N(lifetime),
                revision: N(revision),
                app_id: app.into(),
                app_name: "Chat".into(),
                title: Some("Alex".into()),
                preview: Some(text.into()),
                source: NotificationSourceKind::Ordinary,
                ongoing: false,
                foreground_service: false,
                clearable: true,
                private_or_hidden: false,
                sensitive,
                single_remote_input: true,
            },
        })
        .await
        .unwrap();
}

async fn remove(source: &Bridge, lifetime: u64) {
    source
        .events
        .send(Event::Remove {
            user_session: source.user_session,
            lifetime: N(lifetime),
        })
        .await
        .unwrap();
}

async fn intent(sink: &Bridge, item: &Item, intent: Intent) {
    sink.events
        .send(Event::Intent {
            user_session: sink.user_session,
            origin_device_id: item.origin_device_id,
            epoch: item.epoch,
            item_id: item.card.item_id,
            revision: item.card.revision,
            intent,
        })
        .await
        .unwrap();
}

async fn next(bridge: &mut Bridge) -> Command {
    timeout(WAIT, bridge.commands.recv())
        .await
        .expect("host command timed out")
        .expect("bridge retired")
}

pub(super) async fn show(sink: &mut Bridge) -> (Item, bool) {
    let Command::Show {
        user_session,
        item,
        popup,
        ..
    } = next(sink).await
    else {
        panic!("expected display")
    };
    assert_eq!(user_session, sink.user_session);
    (item, popup)
}

pub(super) async fn cleared(sink: &mut Bridge, item: &Item) {
    assert_eq!(
        next(sink).await,
        Command::ClearScope {
            user_session: sink.user_session,
            origin_device_id: item.origin_device_id,
            epoch: item.epoch,
        }
    );
}

async fn hidden(sink: &mut Bridge, item: &Item) {
    assert_eq!(
        next(sink).await,
        Command::Hide {
            user_session: sink.user_session,
            origin_device_id: item.origin_device_id,
            epoch: item.epoch,
            item_id: item.card.item_id,
        }
    );
}

fn act(item: &Item, action: Action) -> Intent {
    let token = item
        .card
        .actions
        .iter()
        .find(|a| a.kind == action.kind())
        .unwrap();
    Intent::Act {
        action_id: token.action_id,
        action,
    }
}

async fn dequeue_invocation(
    source: &mut Bridge,
    sink: &mut Bridge,
    item: &Item,
    action: Action,
) -> NotificationInvocation {
    intent(sink, item, act(item, action.clone())).await;
    let Command::Pending {
        request_id,
        item_id,
        ..
    } = next(sink).await
    else {
        panic!("missing pending action")
    };
    assert_eq!(item_id, item.card.item_id);
    let (updated, popup) = show(sink).await;
    assert!(!popup && updated.card.actions.iter().all(|a| a.kind != action.kind()));
    let command = next(source).await;
    let Some(Event::CheckInvocation { invocation, .. }) = command.invocation_check() else {
        panic!("missing check identity")
    };
    assert_eq!(invocation.item_id, item_id);
    let Command::Invoke {
        user_session,
        epoch,
        request_id: received,
        revision,
        lifetime,
        action: actual,
        ..
    } = command
    else {
        panic!("missing invocation")
    };
    assert_eq!(user_session, source.user_session);
    assert_eq!(
        (epoch, received, revision),
        (item.epoch, request_id, item.card.revision)
    );
    assert_eq!(lifetime, N(1));
    assert_eq!(actual, action);
    invocation
}

async fn invoke(
    source: &mut Bridge,
    sink: &mut Bridge,
    item: &Item,
    action: Action,
) -> NotificationId {
    let invocation = dequeue_invocation(source, sink, item, action).await;
    for first in [true, false] {
        source
            .events
            .send(Event::CheckInvocation {
                user_session: source.user_session,
                invocation,
            })
            .await
            .unwrap();
        let Command::InvocationChecked {
            user_session,
            invocation: checked,
            decision,
        } = next(source).await
        else {
            panic!("missing execution decision")
        };
        assert_eq!(user_session, source.user_session);
        assert_eq!(checked, invocation);
        if first {
            assert!(matches!(decision, Decision::Allowed { .. }));
        } else {
            assert_eq!(decision, Decision::Stale);
        }
    }
    invocation.request_id
}

async fn denied(client: &NativeClient, provider: &NativeClient) {
    let error = timeout(WAIT, client.test_notification_open(provider.address()))
        .await
        .unwrap()
        .expect_err("unexpected Ready");
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::PermissionDenied)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_switch_and_acl_do_not_replace_current_private_consent() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let original = attach(&a);
    a.enable_notifications().await.unwrap();
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    preferences(&original, &b, Direction::Provide, Preview::Always).await;
    a.close().await.unwrap();
    let a = NativeClient::open(root.path().join("owner"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let source = attach(&a);
    let mut sink = attach(&b);
    assert!(original.events.is_closed() && a.notification_status().enabled);
    b.sync_services(a.address()).await.unwrap();
    post(&source, 1, 1, "Before consent").await;
    denied(&b, &a).await;
    preferences(&sink, &a, Direction::Receive, Preview::Always).await;
    source
        .events
        .send(Event::Preferences {
            user_session: source.user_session,
            peer: id(&b),
            direction: Direction::Provide,
            preferences: NotificationPreferencesDto {
                enabled: true,
                preview: Preview::Never,
                app_blocklist: vec!["org.blocked".into()],
                ..Default::default()
            },
        })
        .await
        .unwrap();
    wait_for(WAIT, "both private choices", || {
        a.notification_status().active_subscriptions == 1
            && b.notification_status().active_subscriptions == 1
    })
    .await;
    post(&source, 1, 2, "Old update").await;
    publish(&source, 2, 1, "Excluded", false, "org.blocked").await;
    post(&source, 3, 1, "Allowed").await;
    let (item, _) = show(&mut sink).await;
    assert!(item.card.title.is_none() && item.card.preview.is_none());
    assert!(item.card.actions.is_empty());
    remove(&source, 3).await;
    hidden(&mut sink, &item).await;
    assert_eq!(b.notification_status().visible_cards, 0);
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_invocations_require_the_original_revision_consent_and_authority() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let mut source = attach(&a);
    let mut sink = attach(&b);
    a.enable_notifications().await.unwrap();
    let revision =
        grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
            .await
            .unwrap();
    subscribe(&a, &b, &source, &sink).await;
    let check = |session, invocation| a.notifications().check_invocation(session, invocation);
    post(&source, 1, 1, "Original").await;
    let (item, _) = show(&mut sink).await;
    let old = dequeue_invocation(&mut source, &mut sink, &item, Action::Dismiss).await;
    post(&source, 1, 2, "Updated").await;
    assert_eq!(check(source.user_session, old), Decision::Stale);
    let (updated, _) = show(&mut sink).await;
    let changed = dequeue_invocation(&mut source, &mut sink, &updated, Action::Dismiss).await;
    preferences(&source, &b, Direction::Provide, Preview::Never).await;
    assert_eq!(check(source.user_session, changed), Decision::Stale);
    let replacement = attach(&a);
    assert_eq!(check(source.user_session, changed), Decision::Denied);
    let mut sink = attach(&b);
    source = replacement;
    subscribe(&a, &b, &source, &sink).await;
    post(&source, 1, 1, "New session").await;
    let (new, _) = show(&mut sink).await;
    assert_ne!(item.epoch, new.epoch);
    assert_eq!(check(source.user_session, old), Decision::Stale);
    let revoked = dequeue_invocation(&mut source, &mut sink, &new, Action::Dismiss).await;
    a.set_service_rule(
        a.status().await.node.node_id,
        Service::Notifications,
        Some(revision),
        ServiceRule::default(),
    )
    .await
    .unwrap();
    assert!(!matches!(
        check(source.user_session, revoked),
        Decision::Allowed { .. }
    ));
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_switch_survives_restart_and_can_be_disabled_without_a_bridge() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources).await;
    a.notifications().set_capabilities(
        Capability::Unsupported,
        Capability::Ready,
        Capability::Ready,
    );
    let bridge = a.notifications().attach_bridge();
    a.enable_notifications().await.unwrap();
    let status = a.service_status().await.unwrap();
    let row = status["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["service"] == "notifications")
        .unwrap();
    assert_eq!(row["master_enabled"], true);
    assert_eq!(row["capable"], false);
    assert_eq!(row["enabled"], false);
    a.close().await.unwrap();
    assert!(bridge.events.is_closed());
    let reopened = NativeClient::open(root.path().join("owner"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(reopened.notification_status().enabled);
    assert_eq!(
        reopened.notification_status().receive,
        Capability::Unsupported
    );
    reopened.disable_notifications().await.unwrap();
    reopened.close().await.unwrap();
    let stopped = NativeClient::open(root.path().join("owner"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert_eq!(stopped.notification_status(), Default::default());
    stopped.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_cards_clicks_single_use_actions_and_withdrawal() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let mut source = attach(&a);
    let mut sink = attach(&b);
    assert!(!a.notification_status().enabled);
    a.test_fail_next_local_policy_replace().await;
    assert!(a.enable_notifications().await.is_err());
    assert!(!a.notification_status().enabled);
    a.enable_notifications().await.unwrap();
    b.sync_services(a.address()).await.unwrap();
    denied(&b, &a).await;
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    subscribe(&a, &b, &source, &sink).await;

    post(&source, 1, 1, "Lunch?").await;
    let (first, popup) = show(&mut sink).await;
    assert!(popup);
    assert_eq!(first.origin_device_id, id(&a));
    assert_eq!(first.card.preview.as_deref(), Some("Lunch?"));
    post(&source, 1, 2, "Lunch today?").await;
    let (item, popup) = show(&mut sink).await;
    assert!(!popup);
    assert_eq!(first.card.item_id, item.card.item_id);
    assert_eq!(item.card.revision, N(2));
    assert_eq!(item.card.preview.as_deref(), Some("Lunch today?"));
    assert_eq!(b.notification_status().visible_cards, 1);

    intent(&sink, &item, Intent::Click).await;
    assert_eq!(
        next(&mut sink).await,
        Command::Navigate {
            user_session: sink.user_session,
            target: Target::OpenDeviceDetail {
                origin_device_id: id(&a)
            },
        }
    );
    enable_notification_click_target(&a, &b).await;
    intent(&sink, &item, Intent::Click).await;
    assert_eq!(
        next(&mut sink).await,
        Command::Navigate {
            user_session: sink.user_session,
            target: Target::OpenDesktopStreamViewOnly {
                origin_device_id: id(&a)
            },
        }
    );

    let reply = Action::Reply {
        text: "See you there".into(),
    };
    let request_id = invoke(&mut source, &mut sink, &item, reply.clone()).await;
    source
        .events
        .send(Event::Outcome {
            user_session: source.user_session,
            epoch: item.epoch,
            request_id,
            outcome: Outcome::Dispatched,
        })
        .await
        .unwrap();
    assert!(matches!(next(&mut sink).await, Command::Result {
        request_id: r, outcome: Outcome::Dispatched, ..
    } if r == request_id));
    intent(&sink, &item, act(&item, reply)).await;
    assert!(matches!(next(&mut sink).await, Command::Pending { .. }));
    assert!(matches!(
        next(&mut sink).await,
        Command::Result {
            outcome: Outcome::Stale,
            ..
        }
    ));
    // A replay would precede the dismissal on the same ordered channel.
    let dismiss = invoke(&mut source, &mut sink, &item, Action::Dismiss).await;
    source
        .events
        .send(Event::Outcome {
            user_session: source.user_session,
            epoch: item.epoch,
            request_id: dismiss,
            outcome: Outcome::Dispatched,
        })
        .await
        .unwrap();
    remove(&source, 1).await;
    assert!(matches!(next(&mut sink).await, Command::Result {
        request_id: r, outcome: Outcome::ConfirmedRemoved, ..
    } if r == dismiss));
    hidden(&mut sink, &item).await;
    assert_eq!(b.notification_status().visible_cards, 0);

    post(&source, 2, 1, "OTP 482 510").await;
    let (otp, _) = show(&mut sink).await;
    assert_ne!(otp.card.item_id, item.card.item_id);
    assert!(otp.card.title.is_none() && otp.card.preview.is_none());
    assert!(otp.card.actions.iter().all(|a| a.kind != Kind::Reply));
    remove(&source, 2).await;
    hidden(&mut sink, &otp).await;
    publish(&source, 3, 1, "Lunch?", true, "org.example.chat").await;
    let (sensitive, _) = show(&mut sink).await;
    assert!(sensitive.card.title.is_none() && sensitive.card.preview.is_none());
    assert!(sensitive.card.actions.iter().all(|a| a.kind != Kind::Reply));
    intent(&sink, &sensitive, Intent::HideLocal).await;
    hidden(&mut sink, &sensitive).await;
    post(&source, 3, 2, "Still hidden").await;
    post(&source, 4, 1, "Separate item").await;
    let (separate, _) = show(&mut sink).await;
    assert_eq!(separate.card.preview.as_deref(), Some("Separate item"));
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_bridges_retire_even_with_always_and_old_callbacks_cannot_resume() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let mut source = attach(&a);
    let mut sink = attach(&b);
    a.enable_notifications().await.unwrap();
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    subscribe(&a, &b, &source, &sink).await;
    post(&source, 1, 1, "Visible").await;
    let (item, _) = show(&mut sink).await;
    assert!(item.card.preview.is_some());
    b.notifications().suspend(Suspension::Locked).await;
    assert_eq!(b.notification_status().visible_cards, 0);
    cleared(&mut sink, &item).await;
    assert!(sink.events.is_closed());
    let old = sink.user_session;
    sink = attach(&b);
    assert!(sink.user_session > old);
    b.notifications().detach_bridge(old, Suspension::Detached);
    preferences(&sink, &a, Direction::Receive, Preview::WhenUnlocked).await;
    wait_for(WAIT, "unlocked receiver", || {
        b.notification_status().active_subscriptions == 1
    })
    .await;
    post(&source, 2, 1, "Unlocked").await;
    let (item, _) = show(&mut sink).await;
    assert_eq!(item.card.preview.as_deref(), Some("Unlocked"));
    preferences(&sink, &a, Direction::Receive, Preview::Never).await;
    cleared(&mut sink, &item).await;
    wait_for(WAIT, "private subscription", || {
        b.notification_status().active_subscriptions == 1
    })
    .await;
    post(&source, 3, 1, "Hidden").await;
    let (item, _) = show(&mut sink).await;
    assert!(item.card.title.is_none() && item.card.preview.is_none());
    assert!(item.card.actions.iter().all(|a| a.kind != Kind::Reply));
    a.notifications().suspend(Suspension::Locked).await;
    assert!(source.events.is_closed());
    cleared(&mut sink, &item).await;
    source = attach(&a);
    denied(&b, &a).await;
    subscribe(&a, &b, &source, &sink).await;
    post(&source, 1, 1, "New session").await;
    let (item, _) = show(&mut sink).await;
    assert_eq!(item.card.preview.as_deref(), Some("New session"));
    let replacement = b.notifications().attach_bridge();
    cleared(&mut sink, &item).await;
    assert!(replacement.user_session > sink.user_session && sink.events.is_closed());
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

async fn unread_unknown(sink: &mut Bridge, item: &Item, cleared_first: bool) {
    let mut receipts = NotificationReceipts::new(sink.user_session);
    let mut other = NotificationReceipts::new(N(sink.user_session.0 + 1));
    let pending = next(sink).await;
    let Command::Pending { request_id, .. } = pending else {
        panic!("missing pending")
    };
    if !cleared_first {
        let (update, popup) = show(sink).await;
        assert_eq!(update.card.item_id, item.card.item_id);
        assert!(!popup);
    }
    let result = next(sink).await;
    assert_eq!(
        result,
        Command::Result {
            user_session: sink.user_session,
            origin_device_id: item.origin_device_id,
            epoch: item.epoch,
            request_id,
            outcome: Outcome::Unknown,
        }
    );
    for command in [&pending, &result] {
        assert!(receipts.observe(command) && other.observe(command));
    }
    if !cleared_first {
        let clear = next(sink).await;
        assert_eq!(
            clear,
            Command::ClearScope {
                user_session: sink.user_session,
                origin_device_id: item.origin_device_id,
                epoch: item.epoch,
            }
        );
        assert!(receipts.observe(&clear));
    }
    let mut late = result.clone();
    if let Command::Result { outcome, .. } = &mut late {
        *outcome = Outcome::Dispatched;
    }
    assert!(receipts.observe(&late));
    assert_eq!(receipts.drain(), vec![pending, result]);
    assert!(receipts.observe(&late));
    assert!(receipts.drain().is_empty() && other.drain().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_action_write_fences_dequeued_frames_and_keeps_unread_receipts() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let mut source = attach(&a);
    let mut sink = attach(&b);
    a.enable_notifications().await.unwrap();
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    subscribe(&a, &b, &source, &sink).await;
    for (lifetime, started) in [(1, false), (2, true)] {
        post(&source, lifetime, 1, "Visible").await;
        let (item, _) = show(&mut sink).await;
        let (reached, resume, retired) = b
            .notifications()
            .test_pause_notification_write(id(&a), started)
            .unwrap();
        intent(&sink, &item, act(&item, Action::Dismiss)).await;
        timeout(WAIT, reached.cancelled()).await.unwrap();
        let reconnect = b.notifications().test_interrupt_receive(id(&a)).unwrap();
        wait_for(WAIT, "paused writer interrupted", || {
            b.notification_status().active_subscriptions == 0
        })
        .await;
        assert_eq!(retired.is_cancelled(), started);
        unread_unknown(&mut sink, &item, false).await;
        if !started {
            // The UI's second intent reached the gate after ClearScope.
            intent(&sink, &item, act(&item, Action::Dismiss)).await;
            unread_unknown(&mut sink, &item, true).await;
        }
        resume.cancel();
        reconnect.cancel();
        if !started {
            let (restored, popup) = show(&mut sink).await;
            assert_eq!(restored.epoch, item.epoch);
            assert_eq!(restored.card.item_id, item.card.item_id);
            assert!(!popup && restored.card.actions.is_empty());
        } else {
            assert_eq!(b.notification_status().visible_cards, 0);
        }
        assert!(matches!(
            source.commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_silently_intersects_live_cards_without_replaying_reply_or_offline_posts() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let mut source = attach(&a);
    let mut sink = attach(&b);
    a.enable_notifications().await.unwrap();
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    subscribe(&a, &b, &source, &sink).await;
    post(&source, 1, 1, "Keep").await;
    let (keep, _) = show(&mut sink).await;
    post(&source, 2, 1, "Gone").await;
    show(&mut sink).await;
    let pending = dequeue_invocation(
        &mut source,
        &mut sink,
        &keep,
        Action::Reply { text: "Yes".into() },
    )
    .await;
    let release = b.notifications().test_interrupt_receive(id(&a)).unwrap();
    assert!(matches!(next(&mut sink).await, Command::Result {
        request_id, outcome: Outcome::Unknown, ..
    } if request_id == pending.request_id));
    cleared(&mut sink, &keep).await;
    wait_for(WAIT, "provider interruption", || {
        a.notification_status().active_subscriptions == 0
    })
    .await;
    assert_eq!(
        a.notifications()
            .check_invocation(source.user_session, pending),
        Decision::Stale
    );
    remove(&source, 2).await;
    post(&source, 3, 1, "Offline").await;
    release.cancel();
    let (matched, popup) = show(&mut sink).await;
    assert!(!popup && matched.card.actions.is_empty());
    assert_eq!(
        (matched.epoch, matched.card.item_id),
        (keep.epoch, keep.card.item_id)
    );
    assert!(matched.remaining_ms <= keep.remaining_ms);
    assert_eq!(
        a.notifications()
            .check_invocation(source.user_session, pending),
        Decision::Stale
    );
    // The logical scope stays put; the second replacement must advance the
    // carrier generation again, or neither side can validate this LiveSet.
    let second = b.notifications().test_interrupt_receive(id(&a)).unwrap();
    cleared(&mut sink, &keep).await;
    second.cancel();
    let (again, popup) = show(&mut sink).await;
    assert!(!popup && again.card.actions.is_empty());
    assert_eq!(again.epoch, keep.epoch);
    assert_eq!(again.card.item_id, keep.card.item_id);
    assert!(again.remaining_ms <= matched.remaining_ms);
    post(&source, 4, 1, "Fresh").await;
    let (fresh, _) = show(&mut sink).await;
    assert_eq!(fresh.card.preview.as_deref(), Some("Fresh"));
    assert_eq!(b.notification_status().visible_cards, 2);
    assert!(matches!(
        source.commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_local_api_provider_off_preserves_live_receive_intent() {
    use miocube_native::{
        local_api::{LocalApiConnectionContext, LocalApiServer, connect_and_call},
        local_frame::LeaseRegistry,
    };
    use miocube_types::host_ipc::{
        LocalApiAccessTier, LocalApiHostMode, LocalApiRequest as Request,
        LocalApiResponse as Response,
    };
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = Arc::new(admitted_peer(&a, root.path(), "b", resources).await);
    let source = attach(&a);
    let mut sink = attach(&b);
    a.enable_notifications().await.unwrap();
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    subscribe(&a, &b, &source, &sink).await;
    post(&source, 1, 1, "Before either off").await;
    let (first, _) = show(&mut sink).await;
    assert!(!b.notification_status().enabled);

    let server = Arc::new(LocalApiServer::with_client(
        b.clone(),
        root.path().join("b"),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut client, pipe) = tokio::io::duplex(128 * 1024);
    let stop = CancellationToken::new();
    let driver = tokio::spawn({
        let server = server.clone();
        let stop = stop.clone();
        async move {
            server
                .serve_stream(
                    pipe,
                    |_| {
                        Ok(LocalApiConnectionContext {
                            tier: LocalApiAccessTier::Admin,
                            caller_id: "receive-only member".into(),
                            transport_label: "duplex".into(),
                        })
                    },
                    stop,
                )
                .await
        }
    });
    for (revision, content) in [(2, "After first off"), (3, "After repeated off")] {
        assert!(matches!(
            timeout(
                WAIT,
                connect_and_call(
                    &mut client,
                    Request::AclSetService {
                        service: "notifications".into(),
                        enabled: false,
                    },
                ),
            )
            .await
            .unwrap()
            .unwrap(),
            Response::Ok
        ));
        assert!(!b.notification_status().enabled);
        post(&source, 1, revision, content).await;
        let (updated, popup) = show(&mut sink).await;
        assert!(!popup);
        assert_eq!(updated.epoch, first.epoch);
        assert_eq!(updated.card.item_id, first.card.item_id);
        assert_eq!(updated.card.revision, N(revision));
        assert_eq!(updated.card.preview.as_deref(), Some(content));
        assert_eq!(b.notification_status().active_subscriptions, 1);
    }

    a.disable_notifications().await.unwrap();
    cleared(&mut sink, &first).await;
    stop.cancel();
    timeout(WAIT, driver).await.unwrap().unwrap().unwrap();
    drop(b);
    server.shutdown().await;
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

async fn fanout(
    root: &std::path::Path,
) -> (
    iroh_relay::server::Server,
    NativeClient,
    NativeClient,
    NativeClient,
    Bridge,
    Bridge,
    Bridge,
) {
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root, resources.clone()).await;
    let b = admitted_peer(&a, root, "b", resources.clone()).await;
    let c = admitted_peer(&a, root, "c", resources).await;
    let source = attach(&a);
    let sink = attach(&b);
    let other = attach(&c);
    a.enable_notifications().await.unwrap();
    grant_member_service(
        &a,
        Service::Notifications,
        [b.status().await.node.node_id, c.status().await.node.node_id],
    )
    .await
    .unwrap();
    subscribe(&a, &b, &source, &sink).await;
    preferences(&source, &c, Direction::Provide, Preview::Always).await;
    preferences(&other, &a, Direction::Receive, Preview::Always).await;
    c.sync_services(a.address()).await.unwrap();
    wait_for(WAIT, "both receivers active", || {
        a.notification_status().active_subscriptions == 2
            && c.notification_status().active_subscriptions == 1
    })
    .await;
    (relay, a, b, c, source, sink, other)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_revision_hide_retires_only_the_local_lifetime_across_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (relay, a, b, c, mut source, mut sink, mut other) = fanout(root.path()).await;
    post(&source, 1, 1, "First revision").await;
    let (stale, _) = show(&mut sink).await;
    show(&mut other).await;
    post(&source, 1, 2, "Newer revision").await;
    let (current, _) = show(&mut sink).await;
    let (still_visible, _) = show(&mut other).await;
    assert_eq!(current.card.item_id, stale.card.item_id);
    assert_eq!(current.card.revision, N(2));
    assert_eq!(still_visible.card.revision, N(2));
    intent(
        &sink,
        &stale,
        act(
            &stale,
            Action::Reply {
                text: "Stale".into(),
            },
        ),
    )
    .await;
    let Command::Pending { request_id, .. } = next(&mut sink).await else {
        panic!("missing stale-action receipt");
    };
    assert!(matches!(
        next(&mut sink).await,
        Command::Result { request_id: id, outcome: Outcome::Stale, .. } if id == request_id
    ));
    intent(&sink, &stale, Intent::HideLocal).await;
    hidden(&mut sink, &current).await;

    let release = b.notifications().test_interrupt_receive(id(&a)).unwrap();
    cleared(&mut sink, &current).await;
    release.cancel();
    wait_for(WAIT, "hidden receiver recovered", || {
        b.notification_status().active_subscriptions == 1
    })
    .await;
    assert_eq!(b.notification_status().visible_cards, 0);
    assert_eq!(c.notification_status().visible_cards, 1);
    post(&source, 1, 3, "Still only on the other receiver").await;
    let (other_update, popup) = show(&mut other).await;
    assert!(!popup);
    assert_eq!(other_update.card.item_id, still_visible.card.item_id);
    assert_eq!(other_update.card.revision, N(3));
    remove(&source, 1).await;
    hidden(&mut other, &other_update).await;
    post(&source, 2, 1, "New lifetime").await;
    let (fresh, popup) = show(&mut sink).await;
    assert!(popup);
    assert_ne!(fresh.card.item_id, current.card.item_id);
    assert_eq!(fresh.card.preview.as_deref(), Some("New lifetime"));
    assert!(matches!(
        source.commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    c.close().await.unwrap();
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claimed_reply_retracts_other_receivers_token_without_dismissing_the_card() {
    let root = tempfile::tempdir().unwrap();
    let (relay, a, b, c, mut source, mut sink, mut other) = fanout(root.path()).await;
    let reply = Action::Reply {
        text: "See you".into(),
    };
    post(&source, 1, 1, "First offer").await;
    let (first, _) = show(&mut sink).await;
    let (second, _) = show(&mut other).await;
    let competing_intent = act(&second, reply.clone());
    let winner = invoke(&mut source, &mut sink, &first, reply).await;

    let (retracted, popup) = show(&mut other).await;
    assert!(!popup);
    assert_eq!(retracted.epoch, second.epoch);
    assert_eq!(retracted.card.item_id, second.card.item_id);
    assert_eq!(retracted.card.revision, second.card.revision);
    assert_eq!(
        retracted
            .card
            .actions
            .iter()
            .map(|action| action.kind)
            .collect::<Vec<_>>(),
        [Kind::Dismiss]
    );
    intent(&other, &second, competing_intent).await;
    let Command::Pending { request_id, .. } = next(&mut other).await else {
        panic!("missing competing reply receipt");
    };
    assert!(matches!(
        next(&mut other).await,
        Command::Result { request_id: id, outcome: Outcome::Stale, .. } if id == request_id
    ));
    source
        .events
        .send(Event::Outcome {
            user_session: source.user_session,
            epoch: first.epoch,
            request_id: winner,
            outcome: Outcome::Dispatched,
        })
        .await
        .unwrap();
    assert!(matches!(
        next(&mut sink).await,
        Command::Result { request_id, outcome: Outcome::Dispatched, .. } if request_id == winner
    ));
    assert_eq!(b.notification_status().visible_cards, 1);
    assert_eq!(c.notification_status().visible_cards, 1);
    assert!(matches!(
        source.commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    post(&source, 1, 2, "Second offer").await;
    let (b_revised, b_popup) = show(&mut sink).await;
    let (c_revised, c_popup) = show(&mut other).await;
    for (revised, popup, old) in [(&b_revised, b_popup, first), (&c_revised, c_popup, second)] {
        assert!(!popup);
        assert_eq!(revised.card.item_id, old.card.item_id);
        assert_eq!(revised.card.revision, N(2));
        assert!(
            revised
                .card
                .actions
                .iter()
                .any(|action| action.kind == Kind::Reply)
        );
    }

    // Both bridges now try before either one consumes its updated feed.
    let reply = Action::Reply {
        text: "Racing reply".into(),
    };
    tokio::join!(
        intent(&sink, &b_revised, act(&b_revised, reply.clone())),
        intent(&other, &c_revised, act(&c_revised, reply.clone())),
    );
    let offer = next(&mut source).await;
    let Some(Event::CheckInvocation { invocation, .. }) = offer.invocation_check() else {
        panic!("one new-revision invocation should win, got {offer:?}");
    };
    assert!(matches!(
        a.notifications()
            .check_invocation(source.user_session, invocation),
        Decision::Allowed { .. }
    ));
    let Command::Invoke {
        recipient_device_id,
        revision,
        ..
    } = offer
    else {
        unreachable!("only Invoke has an invocation check")
    };
    assert_eq!(revision, N(2));
    assert!([id(&b), id(&c)].contains(&recipient_device_id));
    source
        .events
        .send(Event::Outcome {
            user_session: source.user_session,
            epoch: invocation.epoch,
            request_id: invocation.request_id,
            outcome: Outcome::Dispatched,
        })
        .await
        .unwrap();

    for (receiver, revised, consumer) in [(&mut sink, &b_revised, &b), (&mut other, &c_revised, &c)]
    {
        let mut pending = None;
        let mut updated = false;
        loop {
            match next(receiver).await {
                Command::Pending {
                    request_id,
                    item_id,
                    ..
                } => {
                    assert_eq!(item_id, revised.card.item_id);
                    assert!(pending.replace(request_id).is_none());
                }
                Command::Show {
                    item, popup: false, ..
                } => {
                    assert!(!updated);
                    assert_eq!(item.card.item_id, revised.card.item_id);
                    assert_eq!(item.card.revision, N(2));
                    assert_eq!(
                        item.card
                            .actions
                            .iter()
                            .map(|action| action.kind)
                            .collect::<Vec<_>>(),
                        [Kind::Dismiss]
                    );
                    updated = true;
                }
                Command::Result {
                    request_id,
                    outcome,
                    ..
                } => {
                    assert!(updated && pending == Some(request_id));
                    if id(consumer) == recipient_device_id {
                        assert_eq!(request_id, invocation.request_id);
                        assert_eq!(outcome, Outcome::Dispatched);
                    } else {
                        assert_eq!(outcome, Outcome::Stale);
                    }
                    break;
                }
                command => panic!("unexpected command in reply race: {command:?}"),
            }
        }
    }
    assert!(matches!(
        source.commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    c.close().await.unwrap();
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismissal_stays_pending_without_readback_until_the_source_remove_callback() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let mut source = attach(&a);
    let mut sink = attach(&b);
    a.enable_notifications().await.unwrap();
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    subscribe(&a, &b, &source, &sink).await;

    post(&source, 1, 1, "To dismiss").await;
    let (item, _) = show(&mut sink).await;
    let request_id = invoke(&mut source, &mut sink, &item, Action::Dismiss).await;
    // The local adapter has consumed the invocation, but its immediate
    // readback was unavailable. No terminal outcome is sent back yet.
    assert!(
        timeout(Duration::from_millis(150), sink.commands.recv())
            .await
            .is_err()
    );
    assert_eq!(b.notification_status().visible_cards, 1);
    intent(&sink, &item, act(&item, Action::Dismiss)).await;
    let Command::Pending {
        request_id: duplicate,
        ..
    } = next(&mut sink).await
    else {
        panic!("missing duplicate request receipt");
    };
    assert_ne!(request_id, duplicate);
    assert!(matches!(
        next(&mut sink).await,
        Command::Result { request_id, outcome: Outcome::Stale, .. } if request_id == duplicate
    ));
    remove(&source, 1).await;
    assert!(matches!(
        next(&mut sink).await,
        Command::Result { request_id: id, outcome: Outcome::ConfirmedRemoved, .. } if id == request_id
    ));
    hidden(&mut sink, &item).await;
    assert!(matches!(
        source.commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_live_set_replays_silently_without_a_reader_between_clear_and_recovery() {
    use miocube_core::notifications::NotificationDrawer;
    use std::collections::BTreeMap;

    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let b = admitted_peer(&a, root.path(), "b", resources).await;
    let source = attach(&a);
    let mut sink = attach(&b);
    a.enable_notifications().await.unwrap();
    grant_member_service(&a, Service::Notifications, [b.status().await.node.node_id])
        .await
        .unwrap();
    subscribe(&a, &b, &source, &sink).await;

    let started = tokio::time::Instant::now();
    let now = || started.elapsed().as_millis() as u64;
    let mut drawer = NotificationDrawer::new(sink.user_session);
    let mut expected = BTreeMap::new();
    // Two batches keep the source's in-flight update budget independent of
    // the receiver's full-size retained set.
    for first in [1, 33] {
        for lifetime in first..first + 32 {
            post(&source, lifetime, 1, &format!("Message {lifetime}")).await;
        }
        for _ in 0..32 {
            let command = next(&mut sink).await;
            let Command::Show { item, .. } = &command else {
                panic!("expected live card, got {command:?}");
            };
            assert!(
                expected
                    .insert(item.card.item_id, item.card.preview.clone())
                    .is_none()
            );
            assert!(drawer.observe(now(), &command));
        }
    }
    assert_eq!(drawer.snapshot(now()).len(), 64);
    for read_after_clear in [false, true] {
        let release = b.notifications().test_interrupt_receive(id(&a)).unwrap();
        let clear = next(&mut sink).await;
        assert!(matches!(clear, Command::ClearScope { .. }));
        assert!(drawer.observe(now(), &clear));
        if read_after_clear {
            assert!(drawer.snapshot(now()).is_empty());
        }
        release.cancel();
        for _ in 0..expected.len() {
            let command = next(&mut sink).await;
            assert!(matches!(&command,
                Command::Show { item, popup: false, .. }
                    if item.card.revision == N(1) && item.card.actions.is_empty()
            ));
            assert!(drawer.observe(now(), &command));
        }
        assert_eq!(
            drawer
                .snapshot(now())
                .into_iter()
                .map(|item| (item.card.item_id, item.card.preview))
                .collect::<BTreeMap<_, _>>(),
            expected
        );
        if !read_after_clear {
            remove(&source, 1).await;
            let command = next(&mut sink).await;
            let Command::Hide { item_id, .. } = &command else {
                panic!("expected withdrawal")
            };
            assert_eq!(
                expected.remove(item_id).flatten().as_deref(),
                Some("Message 1")
            );
            assert!(drawer.observe(now(), &command));
        }
    }
    post(&source, 65, 1, "After recovery").await;
    let (fresh, _) = show(&mut sink).await;
    assert_eq!(fresh.card.preview.as_deref(), Some("After recovery"));
    assert_eq!(b.notification_status().visible_cards, 64);
    b.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redeemed_web_guest_cannot_request_or_open_notifications() {
    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let a = new_owner(root.path(), resources.clone()).await;
    let _source = attach(&a);
    a.enable_notifications().await.unwrap();
    let provider = a.status().await.node.node_id;
    let guest_rule = || ServiceRule {
        guests: true,
        ..Default::default()
    };
    assert!(
        a.set_service_rule(provider, Service::Notifications, None, guest_rule())
            .await
            .is_err()
    );
    let expires = service_policy::now() + 300;
    assert!(
        a.issue_service_guest(a.address(), Service::Notifications, expires)
            .await
            .is_err()
    );
    let origin = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    a.enable_web(
        vec![format!("http://{}", origin.local_addr().unwrap())],
        vec![],
    )
    .await
    .unwrap();
    let prev_web = a.service_rule_status(Service::Web).await.unwrap().revision;
    a.set_service_rule(provider, Service::Web, prev_web, guest_rule())
        .await
        .unwrap();
    let invite = a
        .issue_service_guest(a.address(), Service::Web, expires)
        .await
        .unwrap();
    let guest = NativeClient::join_guest_with_resources(
        root.path().join("guest"),
        &invite,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .unwrap();
    assert_eq!(guest.redeem_guest().await.unwrap()["stage"], "GuestActive");
    denied(&guest, &a).await;
    assert!(guest.enable_notifications().await.is_err());
    assert_eq!(a.notification_status().active_subscriptions, 0);
    guest.close().await.unwrap();
    a.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[test]
fn signed_guest_envelope_rejects_notifications_even_with_matching_roles_and_token() {
    use miocube_native::{management_auth::NetworkAnchor, service_policy::ServiceAction};
    use p2panda_core::{Hash, Header, SigningKey};
    #[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
    struct InvitationRecord {
        version: u8,
        anchor: NetworkAnchor,
        nonce: [u8; 16],
        management: Vec<Hash>,
        command: ServiceAction,
    }
    let issuer = SigningKey::generate();
    let provider = SigningKey::generate();
    let anchor = NetworkAnchor {
        root: SigningKey::generate().verifying_key(),
        genesis: Hash::digest(b"fixture"),
    };
    let token = [7u8; 32];
    let contact = |key: &SigningKey| {
        serde_json::json!({
            "node": hex::encode(key.verifying_key().as_bytes()), "relays": [], "ips": [], "custom": []
        })
    };
    let signed = |service| {
        let record = Header::<InvitationRecord>::builder()
            .build(
                &issuer,
                InvitationRecord {
                    version: 1,
                    anchor,
                    nonce: [3; 16],
                    management: vec![anchor.genesis],
                    command: ServiceAction::InviteGuest {
                        provider: provider.verifying_key(),
                        service,
                        token_hash: Hash::digest(token),
                        created: 1,
                        expires: 2,
                    },
                },
            )
            .encode();
        let envelope = serde_json::json!({
            "anchor": anchor, "record": record, "token": token,
            "issuer": contact(&issuer), "provider": contact(&provider), "bootstrap": {"relays": []}
        });
        GuestInvitation::decode(&serde_json::to_vec(&envelope).unwrap())
    };
    assert!(signed(Service::Files).is_ok());
    assert!(signed(Service::Notifications).is_err());
}

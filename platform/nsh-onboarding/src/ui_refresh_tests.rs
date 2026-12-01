use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};

use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, MountItem, Points, Size, time::Clock,
};

use super::*;

#[component]
fn ReadyDuringRefresh() -> impl IntoElement {
    let stage = Snapshot {
        stage: Stage::Ready,
        devices: vec![node::Device {
            id: "local-device".into(),
            display_name: Some("Local device".into()),
            own: true,
            administrator: false,
        }],
        message: "Initial status".into(),
        ..Default::default()
    };
    static WORKER: OnceLock<Worker> = OnceLock::new();
    let ui = Ui {
        worker: WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
        }),
        #[cfg(windows)]
        owner: Owner::current(),
        state: signal(stage),
        draft: signal(String::new()),
        initial_alias: signal(String::new()),
        alias_edit: signal(None),
        message: signal(String::new()),
        tab: signal(Tab::Devices),
        confirmation: signal(None),
        #[cfg(windows)]
        desktop_input: desktop_input::Panel::new(),
        #[cfg(windows)]
        links: links::Panel::new(),
        #[cfg(target_os = "android")]
        recovery_exported: signal(false),
    };
    element::set_interval(Duration::from_secs(2), move || {
        ui.state
            .update(|snapshot| snapshot.message = "Updated status".into());
    });
    view()
        .child(ui.screen_region())
        .child(text(move || ui.state.with(|state| state.message.clone())))
}

#[test]
fn ready_navigation_survives_status_refresh() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    core.mount_root(&element::Root::of::<ReadyDuringRefresh>());
    let initial = core.commit().expect("ready screen mounted");
    let parents: BTreeMap<_, _> = initial
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Insert { parent, child, .. } => Some((*child, *parent)),
            _ => None,
        })
        .collect();
    let label = initial
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == "剪贴板" => Some(*id),
            _ => None,
        })
        .expect("real clipboard navigation label");
    let control = std::iter::successors(Some(label), |node| parents.get(node).copied())
        .find(|node| {
            initial.items.iter().any(|item| {
                matches!(item, MountItem::Events { id, events } if id == node && events.contains(EventKind::Press))
            })
        })
        .expect("press node for the original navigation control");

    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let refreshed = core.commit().expect("status refresh applied");
    assert!(refreshed.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "Updated status")
    }));
    assert!(
        !refreshed
            .items
            .iter()
            .any(|item| { matches!(item, MountItem::Delete { id } if *id == control) }),
        "status refresh deleted the unchanged navigation press node {control}"
    );
    assert!(core.component_event(control, EventKind::Press, &EventPayload::None));
    let navigated = core.commit().expect("original control navigated");
    assert!(navigated.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "剪贴板状态暂不可用。")
    }));
}

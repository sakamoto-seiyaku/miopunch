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
        devices: vec![
            node::Device {
                id: "local-device".into(),
                display_name: Some("Local device".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: "remote-device".into(),
                display_name: Some("Original peer".into()),
                own: false,
                administrator: false,
            },
        ],
        requests: vec![node::PendingRequest {
            applicant: "pending-device".into(),
            id: "pending-request".into(),
            display_name: None,
        }],
        administrator: true,
        holds_genesis: true,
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
        ui.state.update(|snapshot| {
            if snapshot.message == "Initial status" {
                snapshot.message = "Updated status".into();
            } else {
                snapshot.devices[1].display_name = Some("Renamed peer".into());
                snapshot.devices.push(node::Device {
                    id: "another-device".into(),
                    display_name: Some("New peer".into()),
                    own: false,
                    administrator: false,
                });
            }
        });
    });
    view()
        .child(ui.screen_region())
        .child(text(move || ui.state.with(|state| state.message.clone())))
}

#[test]
fn ready_screen_keeps_unchanged_controls_during_refresh() {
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
    let press_node = |label| {
        let label_node = initial.items.iter().find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == label => Some(*id),
            _ => None,
        });
        std::iter::successors(label_node, |node| parents.get(node).copied())
            .find(|node| {
                initial.items.iter().any(|item| {
                    matches!(item, MountItem::Events { id, events } if id == node && events.contains(EventKind::Press))
                })
            })
            .unwrap_or_else(|| panic!("original press node for {label}"))
    };
    let controls = ["剪贴板", "保存别名", "移除设备", "允许加入"].map(press_node);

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
            .any(|item| { matches!(item, MountItem::Delete { id } if controls.contains(id)) }),
        "status refresh deleted unchanged controls"
    );

    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let refreshed = core.commit().expect("device refresh applied");
    for label in ["Renamed peer", "New peer"] {
        assert!(refreshed.items.iter().any(|item| {
            matches!(item, MountItem::Text { text, .. } if text.text.contains(label))
        }));
    }
    for (label, node) in ["剪贴板", "保存别名", "移除设备", "允许加入"]
        .into_iter()
        .zip(controls)
    {
        assert!(
            !refreshed
                .items
                .iter()
                .any(|item| { matches!(item, MountItem::Delete { id } if *id == node) }),
            "unrelated device refresh deleted the original {label} press node {node}"
        );
    }
    let [navigation, save_alias, ..] = controls;
    assert!(core.component_event(save_alias, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(navigation, EventKind::Press, &EventPayload::None));
    let navigated = core.commit().expect("original control navigated");
    assert!(navigated.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "剪贴板状态暂不可用。")
    }));
}

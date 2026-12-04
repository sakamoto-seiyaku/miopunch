use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use miopunch_native_probe::{
    clipboard::{ClipboardCapability, ClipboardStatus},
    native_client::{
        MemberAcquisition, MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks,
        MemberPathKind, MemberPathQuality, MemberPing, MemberPingFailure, MemberPingStage,
    },
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, MountItem, Points, Size, time::Clock,
};
use tokio::sync::mpsc::UnboundedReceiver;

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

fn find_press_node(items: &[MountItem], label: &str) -> u32 {
    let parents: BTreeMap<_, _> = items
        .iter()
        .filter_map(|item| match item {
            MountItem::Insert { parent, child, .. } => Some((*child, *parent)),
            _ => None,
        })
        .collect();
    let label_node = items.iter().find_map(|item| match item {
        MountItem::Text { id, text, .. } if text.text == label => Some(*id),
        _ => None,
    });
    std::iter::successors(label_node, |node| parents.get(node).copied())
        .find(|node| {
            items.iter().any(|item| {
                matches!(item, MountItem::Events { id, events } if id == node && events.contains(EventKind::Press))
            })
        })
        .unwrap_or_else(|| panic!("original press node for {label}"))
}

#[test]
fn ready_screen_keeps_unchanged_controls_during_refresh() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    core.mount_root(&element::Root::of::<ReadyDuringRefresh>());
    let initial = core.commit().expect("ready screen mounted");
    let controls = ["剪贴板", "保存别名", "移除设备", "允许加入", "复制诊断摘要"]
        .map(|label| find_press_node(&initial.items, label));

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
    for (label, node) in ["剪贴板", "保存别名", "移除设备", "允许加入", "复制诊断摘要"]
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

static PING_ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);
static PING_WORKER: OnceLock<Worker> = OnceLock::new();

#[component]
fn LinksPingDuringRefresh() -> impl IntoElement {
    let network = links::tests::test_network(0);
    let peer = links::tests::test_peer(1);
    let peer_id = peer.to_string();
    let initial_links = links::Snapshot::from_test_parts(
        Some(MemberLinks {
            network,
            peers: vec![MemberLink {
                peer,
                display_name: Some("u22sz".into()),
                session: None,
            }],
            member_data_relay_enabled: true,
            member_data_relay_available: true,
        }),
        Some(PathBuf::from("/tmp/miocube/logs/link-test-1.log")),
    );
    let initial = Snapshot {
        stage: Stage::Ready,
        code: "miopunch://invite/NEVER_EXPOSE_IN_DIAGNOSTICS".into(),
        devices: vec![
            node::Device {
                id: links::tests::test_peer(0).to_string(),
                display_name: Some("LAPTOP".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id,
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        links: initial_links,
        clipboard: Some(clipboard::Panel::from_test_status(
            ClipboardStatus {
                capability: ClipboardCapability::available("windows"),
                enabled: true,
                announced: 3,
                received: 2,
                installed: 2,
                served: 1,
                body_bytes: 512,
                rendered: 1,
                failed: 0,
            },
        )),
        ..Default::default()
    };
    let worker = PING_WORKER.get_or_init(|| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *PING_ACTIONS.lock().expect("ping action receiver") = Some(receiver);
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot::default())),
        }
    });
    let ui = Ui {
        worker,
        owner: Owner::current(),
        state: signal(initial),
        draft: signal(String::new()),
        initial_alias: signal(String::new()),
        alias_edit: signal(None),
        message: signal(String::new()),
        tab: signal(Tab::Links),
        confirmation: signal(None),
        #[cfg(windows)]
        desktop_input: desktop_input::Panel::new(),
        links: links::Panel::new(),
        #[cfg(target_os = "android")]
        recovery_exported: signal(false),
    };
    let step = signal(0u32);
    element::set_interval(Duration::from_secs(1), move || {
        let next_step = step.get() + 1;
        step.set(next_step);
        ui.state.update(|snapshot| match next_step {
            1 => {
                // Ping started -> round 1 completes over Relay path.
                snapshot.links.set_test_ping_running(peer, 1);
                let relay_links = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![MemberLinkPath {
                                id: "p-relay".into(),
                                kind: MemberPathKind::Relay,
                                selected: true,
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(42_500),
                                    lost_packets: Some(1),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping1 = MemberPing {
                    request_id: 1,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Started {
                        local_attempt_id: Some(1),
                    }),
                    total_time: Duration::from_millis(54),
                    response_time: Some(Duration::from_millis(42)),
                    failure: None,
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping1, relay_links));
            }
            2 => {
                // Round 2 upgrades to Direct path and updates RTT synchronously.
                let direct_links = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![
                                MemberLinkPath {
                                    id: "p-relay".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: false,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(42_500),
                                        lost_packets: Some(1),
                                    },
                                },
                                MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_200),
                                        lost_packets: Some(0),
                                    },
                                },
                            ],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping2 = MemberPing {
                    request_id: 2,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Reused),
                    total_time: Duration::from_millis(4),
                    response_time: Some(Duration::from_millis(3)),
                    failure: None,
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping2, direct_links));
            }
            3 => {
                // Round 3 fails with a secret-tainted error; both Links tab and diagnostic strip must redact secrets.
                let current = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![
                                MemberLinkPath {
                                    id: "p-relay".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: false,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(42_500),
                                        lost_packets: Some(1),
                                    },
                                },
                                MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_200),
                                        lost_packets: Some(0),
                                    },
                                },
                            ],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping3 = MemberPing {
                    request_id: 3,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Reused),
                    total_time: Duration::from_millis(500),
                    response_time: None,
                    failure: Some(MemberPingFailure {
                        stage: MemberPingStage::Response,
                        reason: "timeout token=SECRET_XYZ Authorization: Bearer SPACED_SECRET miopunch://invite/LEAK".into(),
                    }),
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping3, current));
            }
            _ => {}
        });
    });

    view()
        .child(ui.screen_region())
        .child(text(move || {
            let message = ui.message.get();
            if message.is_empty() {
                ui.state.with(|state| state.message.clone())
            } else {
                message
            }
        }))
}

#[test]
fn manual_ping_updates_links_and_cross_tab_diagnostic_strip_without_destroying_controls() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.mount_root(&element::Root::of::<LinksPingDuringRefresh>());
    let initial = core.commit().expect("links screen mounted");

    let copy_btn = find_press_node(&initial.items, "复制诊断摘要");
    let relay_btn = find_press_node(&initial.items, "成员数据中继已开启 · 关闭");
    let ping_btn = find_press_node(&initial.items, "Ping");
    let devices_tab = find_press_node(&initial.items, "设备");
    let clipboard_tab = find_press_node(&initial.items, "剪贴板");
    let preserved = [copy_btn, relay_btn, ping_btn, devices_tab, clipboard_tab];

    // Clicking Ping emits StartPing action for the peer.
    assert!(core.component_event(ping_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = PING_ACTIONS.lock().expect("ping action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("StartPing action emitted");
        assert!(matches!(action, Action::StartPing(_, _)));
    }

    // Round 1: Relay path + RTT 42.5 ms appear immediately on both Links tab and diagnostic strip.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round1 = core.commit().expect("round 1 applied");
    assert!(
        !round1
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id))),
        "round 1 ping refresh deleted unchanged controls"
    );
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("1 条会话 · 1 条数据路径 · 当前选中中继 · RTT 42.5 ms"))
    }));
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("链路：会话 1/1 ·") && text.text.contains("中继 · RTT 42.5 ms · 丢包 1 包"))
    }));
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("Ping #1 成功 · 新建会话"))
    }));

    // Click "展开路径" before Round 2 to verify expanded paths stay live and control is retained.
    let expand_btn = find_press_node(&round1.items, "展开路径");
    assert!(core.component_event(expand_btn, EventKind::Press, &EventPayload::None));
    let expanded = core.commit().expect("paths expanded");
    assert!(expanded.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("路径 p-relay · 中继 · 已选中 · RTT 42.5 ms · 累计丢包 1 包"))
    }));

    // Round 2: Direct upgrade + RTT 3.2 ms refresh synchronously without deleting any control.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round2 = core.commit().expect("round 2 applied");
    assert!(
        !round2.items.iter().any(|item| {
            matches!(item, MountItem::Delete { id } if preserved.contains(id) || *id == expand_btn)
        }),
        "round 2 ping refresh deleted unchanged controls"
    );
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("1 条会话 · 2 条数据路径 · 当前选中直连 · RTT 3.2 ms"))
    }));
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("路径 p-direct · 直连 · 已选中 · RTT 3.2 ms · 累计丢包 0 包"))
    }));
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("链路：会话 1/1 ·") && text.text.contains("直连 · RTT 3.2 ms · 丢包 0 包"))
    }));

    // Round 3: Failure updates both diagnostic error line AND Links Ping row with all secrets redacted.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round3 = core.commit().expect("round 3 applied");
    let error_line = round3
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { text, .. } if text.text.starts_with("最近错误：") => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .expect("diagnostic error line updated");
    assert!(error_line.contains("Ping #3 等待响应"));
    assert!(error_line.contains("token=[已隐藏]"));
    assert!(error_line.contains("Authorization: [已隐藏]"));
    assert!(error_line.contains("[已隐藏链接]"));
    for item in &round3.items {
        if let MountItem::Text { text, .. } = item {
            for forbidden in ["SECRET_XYZ", "SPACED_SECRET", "LEAK"] {
                assert!(
                    !text.text.contains(forbidden),
                    "secret `{forbidden}` leaked into UI text: {}",
                    text.text
                );
            }
        }
    }

    // Clicking the same Ping button (now labeled "停止 Ping") emits StopPing.
    assert!(core.component_event(ping_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = PING_ACTIONS.lock().expect("ping action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("StopPing action emitted");
        assert!(matches!(action, Action::StopPing(_, _)));
    }

    // Switch to Devices and Clipboard tabs: diagnostic strip stays mounted without deleting copy_btn.
    assert!(core.component_event(devices_tab, EventKind::Press, &EventPayload::None));
    let on_devices = core.commit().expect("switched to devices");
    assert!(
        !on_devices
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == copy_btn)),
        "tab switch to Devices must keep cross-tab diagnostic strip mounted"
    );

    assert!(core.component_event(clipboard_tab, EventKind::Press, &EventPayload::None));
    let on_clipboard = core.commit().expect("switched to clipboard");
    assert!(
        !on_clipboard
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == copy_btn)),
        "tab switch to Clipboard must keep cross-tab diagnostic strip mounted"
    );

    // Clicking "复制诊断摘要" emits clipboard command with secret-free summary and confirmation notice.
    assert!(core.component_event(copy_btn, EventKind::Press, &EventPayload::None));
    let copied = core.commit().expect("copied diagnostic summary");
    assert!(copied.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "已复制诊断摘要（不含敏感信息）。")
    }));
    let clipboard_cmd = copied
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command { command, .. } => {
                let debug = format!("{command:?}");
                debug.contains("MioCube 诊断摘要").then_some(debug)
            }
            _ => None,
        })
        .expect("clipboard write command emitted");
    assert!(clipboard_cmd.contains("直连 · RTT 3.2 ms · 丢包 0 包"));
    assert!(!clipboard_cmd.contains("NEVER_EXPOSE_IN_DIAGNOSTICS"));
    assert!(!clipboard_cmd.contains("SECRET_XYZ"));
    assert!(!clipboard_cmd.contains("SPACED_SECRET"));
    assert!(!clipboard_cmd.contains("LEAK"));
}

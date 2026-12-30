//! Win11 Fluent 2 UI v4 behavioral & regression tests.
#![cfg(test)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock},
};

use miocube_types::{
    NodeId,
    host_ipc::{
        AclService, AclServiceSummary, HostFeaturesSnapshot, LocalAclSnapshot, LocalApiSecret,
        TerminalEnvironmentsDto, TerminalProviderConfigDto,
    },
    network_policy::{
        CustomNodeCapability, CustomNodeSpec, DataRelayRule, NetworkAccessPolicy,
        NetworkPolicySnapshotDto,
    },
};
#[cfg(feature = "host-runtime")]
use miocube_types::host_ipc::{
    LocalApiForwardEntryDto, RemoteAclServiceSummary, RemoteAclSnapshot, ServeRuleProtocol,
    ServeRuleSummary,
};
use nsh_core::{ApproxTextEngine, Color, Core, EventKind, EventPayload, MountItem, Points, Size};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::{
    Route, SettingsSheetPage, Ui,
    node::{Action, Snapshot, Stage, Worker},
    theme_v4::{AccentPreset, AppearanceMode, PlatformSkin, ThemeConfig, host_tone_for_key},
    ui_refresh_tests::{find_accessible_view, find_press_node},
};
#[cfg(feature = "host-runtime")]
use crate::{
    DevDrawer, InspectorSubpage, Overlay,
    node::TerminalPeerWorkspaces,
    ui_preferences::{DevSecondaryLauncher, DevWebBookmark},
};

#[cfg(feature = "host-runtime")]
use miocube_native::native_client::{
    MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks, MemberPathQuality,
};
#[cfg(feature = "host-runtime")]
use miocube_types::{desktop_stream::PeerStreamCaps, links::MemberPathKind};

use nsh_base::button;
use nsh_core::{element, prelude::*};

fn color_alpha(c: Color) -> u8 {
    (c.0 & 0xff) as u8
}

fn color_rgb24(c: Color) -> u32 {
    (c.0 >> 8) & 0x00ff_ffff
}

fn has_text(items: &[MountItem], expected: &str) -> bool {
    items
        .iter()
        .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected))
}

#[cfg(feature = "host-runtime")]
fn has_text_containing(items: &[MountItem], needle: &str) -> bool {
    items
        .iter()
        .any(|item| matches!(item, MountItem::Text { text, .. } if text.text.contains(needle)))
}

fn has_accessible_view(items: &[MountItem], label: &str) -> bool {
    items.iter().any(|item| match item {
        MountItem::ViewProps { props, .. } => props.accessibility.label.as_deref() == Some(label),
        MountItem::AccessibilityLabel {
            label: Some(name), ..
        } => name.as_ref() == label,
        _ => false,
    })
}

#[cfg(feature = "host-runtime")]
fn find_accessible_view_matching(items: &[MountItem], pred: impl Fn(&str) -> bool) -> u32 {
    items
        .iter()
        .find_map(|item| match item {
            MountItem::ViewProps { id, props, .. }
                if props.accessibility.label.as_deref().is_some_and(&pred) =>
            {
                Some(*id)
            }
            MountItem::AccessibilityLabel {
                id,
                label: Some(name),
            } if pred(name.as_ref()) => Some(*id),
            _ => None,
        })
        .expect("accessible view matching predicate")
}

fn is_disabled(items: &[MountItem], node_id: u32) -> bool {
    items.iter().rev().any(|item| {
        matches!(
            item,
            MountItem::ViewProps { id, props, .. }
                if *id == node_id && props.accessibility.state.disabled
        )
    })
}

fn press(core: &mut Core<ApproxTextEngine>, id: u32) -> Vec<MountItem> {
    assert!(
        core.component_event(id, EventKind::Press, &EventPayload::None),
        "press event for node {id} was not handled"
    );
    core.commit().map(|patch| patch.items).unwrap_or_default()
}

fn type_text(core: &mut Core<ApproxTextEngine>, id: u32, value: &str) -> Vec<MountItem> {
    assert!(
        core.component_event(
            id,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: value.into(),
                count: 1,
            },
        ),
        "change text event for node {id} was not handled"
    );
    core.commit().map(|patch| patch.items).unwrap_or_default()
}

fn drain_actions(rx: &Mutex<Option<UnboundedReceiver<crate::node::Submission>>>) -> Vec<Action> {
    let mut guard = rx.lock().unwrap();
    let Some(receiver) = guard.as_mut() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Ok(sub) = receiver.try_recv() {
        out.push(sub.action);
    }
    out
}

fn driver_button(label: &'static str, on_press: impl Fn() + 'static) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(label)))
        .size(px(1.0))
        .on_press(on_press)
        .into_element()
}

fn make_local_acl_all_enabled(local: NodeId) -> LocalAclSnapshot {
    let all = [
        AclService::DesktopInput,
        AclService::DesktopStream,
        AclService::Clipboard,
        AclService::Notifications,
        AclService::Files,
        AclService::Terminal,
        AclService::TcpForward,
        AclService::UdpForward,
        AclService::Web,
    ];
    LocalAclSnapshot {
        provider: local,
        services: all
            .into_iter()
            .map(|service| AclServiceSummary {
                service,
                supported: true,
                enabled: true,
                active: Some(true),
                members_default_allow: true,
                peer_rules: BTreeMap::new(),
            })
            .collect(),
    }
}

#[cfg(feature = "host-runtime")]
fn remote_acl_row(
    provider: NodeId,
    service: AclService,
    supported: bool,
    enabled: bool,
    allowed: bool,
) -> RemoteAclServiceSummary {
    RemoteAclServiceSummary {
        provider,
        service,
        supported: Some(supported),
        enabled: Some(enabled),
        allowed,
        saved_revision: None,
        members_default_allow: allowed,
        peer_rules: BTreeMap::new(),
    }
}

// ============================================================================
// 1. Palette & Theme Regression (Win11 Fluent 2)
// ============================================================================

#[test]
fn win11_fluent2_palette_and_host_tone_regression() {
    let dark_cfg = ThemeConfig {
        appearance: AppearanceMode::Dark,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: false,
    };
    let light_cfg = ThemeConfig {
        appearance: AppearanceMode::Light,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: false,
    };

    let (dark_flag, dark) = dark_cfg.resolve_palette(PlatformSkin::FluentWin11, true, None);
    let (light_flag, light) = light_cfg.resolve_palette(PlatformSkin::FluentWin11, false, None);
    assert!(dark_flag, "dark mode must resolve as dark");
    assert!(!light_flag, "light mode must resolve as light");

    // 100% opaque ContentDialog & elevated surfaces on both light and dark.
    assert_eq!(color_alpha(dark.bg_elevated), 255);
    assert_eq!(color_alpha(light.bg_elevated), 255);
    assert_eq!(color_alpha(dark.bg_dialog_footer), 255);
    assert_eq!(color_alpha(light.bg_dialog_footer), 255);

    // Dark Mica canvas layer stays at alpha 77 (~30%).
    assert_eq!(color_alpha(dark.bg_canvas), 77);

    // Amber soft was recalibrated away from legacy harsh #fff4ce.
    assert_ne!(color_rgb24(light.amber_soft), 0xfff4ce);
    assert_ne!(color_rgb24(dark.amber_soft), 0xfff4ce);
    assert_eq!(color_rgb24(light.amber_soft), 0xf7efe0);
    assert_eq!(color_rgb24(dark.amber_soft), 0x433519);

    // ToggleSwitch off-state border remains visible on both themes.
    assert!(color_alpha(light.switch_off_border) > 0);
    assert!(color_alpha(dark.switch_off_border) > 0);

    // Host jewel-tone mapping is deterministic and differentiates multiple hosts.
    let keys = [
        "prod-gpu-01",
        "build-runner-02",
        "db-replica-03",
        "edge-hk-04",
        "dev-win11-05",
        "mac-studio-06",
        "nas-home-07",
        "ci-arm-08",
        "staging-09",
        "backup-10",
    ];
    for key in keys {
        assert_eq!(
            host_tone_for_key(&light, key),
            host_tone_for_key(&light, key),
            "light host_tone_for_key must be deterministic for {key}"
        );
        assert_eq!(
            host_tone_for_key(&dark, key),
            host_tone_for_key(&dark, key),
            "dark host_tone_for_key must be deterministic for {key}"
        );
    }
    let distinct_light: BTreeSet<u32> = keys
        .iter()
        .map(|k| host_tone_for_key(&light, k).fg.0)
        .collect();
    let distinct_dark: BTreeSet<u32> = keys
        .iter()
        .map(|k| host_tone_for_key(&dark, k).fg.0)
        .collect();
    assert!(
        distinct_light.len() >= 4,
        "expected >= 4 distinct light host tones, got {}",
        distinct_light.len()
    );
    assert!(
        distinct_dark.len() >= 4,
        "expected >= 4 distinct dark host tones, got {}",
        distinct_dark.len()
    );
}

// ============================================================================
// 2. Win11 Day-0 Shell (Starting / New) & Ordered Policy Tables + Probe Gate
// ============================================================================

#[test]
fn win11_day0_shell_and_ordered_policy_tables_with_probe_gate() {
    // 2a. Stage::Starting renders inside Win11 Day-0 shell (brand MioCube, no nav rail).
    #[component]
    fn Day0StartingHarness() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(
            worker,
            Snapshot {
                stage: Stage::Starting,
                ..Default::default()
            },
        );
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.screen_region()
    }

    let mut starting_core = Core::new(ApproxTextEngine, Size::new(Points(1200.0), Points(820.0)));
    starting_core.set_content_culling(false);
    starting_core.mount_root(&element::Root::of::<Day0StartingHarness>());
    let starting_mount = starting_core.commit().expect("Day-0 Starting mounted");
    assert!(has_text(&starting_mount.items, "MioCube"));
    assert!(!has_accessible_view(&starting_mount.items, "我的设备"));
    assert!(!has_accessible_view(&starting_mount.items, "本机协作"));
    assert!(!has_accessible_view(&starting_mount.items, "设置"));

    // 2b. Stage::New renders Win11 Day-0 shell + 3 ordered tables + probe-gated custom node modal.
    static DAY0_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> =
        Mutex::new(None);

    #[component]
    fn Day0WelcomeHarness() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *DAY0_ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(
            worker,
            Snapshot {
                stage: Stage::New,
                ..Default::default()
            },
        );
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1200.0), Points(820.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<Day0WelcomeHarness>());
    let welcome = core.commit().expect("Day-0 Welcome mounted");

    assert!(has_text(&welcome.items, "MioCube"));
    assert!(!has_accessible_view(&welcome.items, "我的设备"));
    assert!(!has_accessible_view(&welcome.items, "本机协作"));
    assert!(!has_accessible_view(&welcome.items, "设置"));

    // Expand advanced network policy section and verify 3 ordered tables.
    let policy_toggle = find_accessible_view(&welcome.items, "自定义接入策略（进阶）");
    let expanded = press(&mut core, policy_toggle);
    assert!(has_text(&expanded, "信令通道"));
    assert!(has_text(&expanded, "打洞观测"));
    assert!(has_text(&expanded, "数据中继"));
    assert!(has_accessible_view(&expanded, "上移优先级"));
    assert!(has_accessible_view(&expanded, "下移优先级"));

    // Open probe-gated custom server modal.
    let add_server_btn = find_press_node(&expanded, "添加服务器…");
    let modal = press(&mut core, add_server_btn);
    assert!(has_text(&modal, "添加自定义服务器"));
    assert!(has_text(&modal, "探测节点能力"));

    // Confirm "添加" is disabled until probe succeeds.
    let submit_add = find_accessible_view(&modal, "添加");
    assert!(
        is_disabled(&modal, submit_add),
        "Day-0 custom server '添加' must stay disabled before probe passes"
    );

    // Fill URL and click "探测节点能力", verifying Action::ProbeCustomNode dispatch.
    let url_input = find_accessible_view(&modal, "自定义节点地址");
    let after_url = type_text(&mut core, url_input, "https://relay.day0.example");
    let probe_btn = if has_text(&after_url, "探测节点能力") {
        find_press_node(&after_url, "探测节点能力")
    } else {
        find_press_node(&modal, "探测节点能力")
    };
    let _ = drain_actions(&DAY0_ACTIONS);
    let _ = press(&mut core, probe_btn);
    let actions = drain_actions(&DAY0_ACTIONS);
    assert!(
        actions.iter().any(|act| matches!(
            act,
            Action::ProbeCustomNode {
                url,
                auth_token: None
            } if url == "https://relay.day0.example"
        )),
        "expected Action::ProbeCustomNode for Day-0 custom server (got {} actions)",
        actions.len()
    );
}

// ============================================================================
// 3. Win11 Daily (Headless + Relay Pill) + Inspector Tri-State + LocalHost Accordion
// ============================================================================

#[cfg(feature = "host-runtime")]
#[test]
fn win11_daily_headless_relay_pill_inspector_tri_state_and_local_host_accordion() {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct DailyProbeState {
        route: Option<Route>,
        overlay: Option<Overlay>,
        diag_focus_peer: Option<String>,
        inspector_peer: Option<String>,
        inspector_subpage: Option<InspectorSubpage>,
    }

    static PROBE: Mutex<DailyProbeState> = Mutex::new(DailyProbeState {
        route: None,
        overlay: None,
        diag_focus_peer: None,
        inspector_peer: None,
        inspector_subpage: None,
    });

    let relay_ep = crate::links::tests::test_peer(11);
    let relay_id = relay_ep.to_string();

    #[component]
    fn Win11DailyHarness() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });

        let network = crate::links::tests::test_network(10);
        let local_ep = crate::links::tests::test_peer(10);
        let relay_ep = crate::links::tests::test_peer(11);
        let headless_ep = crate::links::tests::test_peer(12);

        let local_id = local_ep.to_string();
        let relay_id = relay_ep.to_string();
        let headless_id = headless_ep.to_string();

        let local_node: NodeId = local_id.parse().unwrap();
        let relay_node: NodeId = relay_id.parse().unwrap();
        let headless_node: NodeId = headless_id.parse().unwrap();

        let mut snapshot = Snapshot {
            stage: Stage::Ready,
            administrator: true,
            holds_genesis: true,
            devices: vec![
                crate::node::Device {
                    id: local_id,
                    display_name: Some("Win11-Main".into()),
                    own: true,
                    administrator: true,
                },
                crate::node::Device {
                    id: relay_id.clone(),
                    display_name: Some("Desk-Relay".into()),
                    own: false,
                    administrator: false,
                },
                crate::node::Device {
                    id: headless_id.clone(),
                    display_name: Some("Build-Headless".into()),
                    own: false,
                    administrator: false,
                },
            ],
            host_features: Some(HostFeaturesSnapshot {
                local_acl: Some(make_local_acl_all_enabled(local_node)),
                remote_acl: Some(RemoteAclSnapshot {
                    subject: local_node,
                    services: vec![
                        remote_acl_row(relay_node, AclService::DesktopStream, true, true, true),
                        remote_acl_row(relay_node, AclService::DesktopInput, true, true, true),
                        remote_acl_row(headless_node, AclService::DesktopStream, false, false, false),
                        remote_acl_row(headless_node, AclService::Terminal, true, true, true),
                    ],
                }),
                serve_rules: None,
                forward_rules: None,
                guests: None,
                network_policy: Some(NetworkPolicySnapshotDto::from_policy(
                    &NetworkAccessPolicy::default_official(),
                    true,
                )),
                local_network_prefs: None,
                daily_subprefs: None,
                web_origins: Vec::new(),
                web_trust_roots_pem: Vec::new(),
                terminal_provider: None,
            }),
            links: crate::links::Snapshot::from_test_parts(
                Some(MemberLinks {
                    network,
                    peers: vec![
                        MemberLink {
                            peer: relay_ep,
                            display_name: Some("Desk-Relay".into()),
                            session: Some(MemberLinkSession {
                                id: Some("sess-relay".into()),
                                paths: vec![MemberLinkPath {
                                    id: "relay-0".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(168_000),
                                        lost_packets: Some(0),
                                    },
                                }],
                            }),
                        },
                        MemberLink {
                            peer: headless_ep,
                            display_name: Some("Build-Headless".into()),
                            session: Some(MemberLinkSession {
                                id: Some("sess-headless".into()),
                                paths: vec![MemberLinkPath {
                                    id: "lan-0".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: Some(miocube_native::AddressScope::PrivateLan),
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(2_000),
                                        lost_packets: Some(0),
                                    },
                                }],
                            }),
                        },
                    ],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                }),
                None,
            ),
            ..Default::default()
        };

        // Configure custom_max_fps on BOTH peers: visual peer shows 144 Hz, headless peer MUST NOT show 120 Hz.
        snapshot.desktop_stream.set_peer_caps_entry(
            &relay_id,
            PeerStreamCaps {
                custom_max_fps: Some(144),
                custom_max_bitrate_mbps: None,
            },
        );
        snapshot.desktop_stream.set_peer_caps_entry(
            &headless_id,
            PeerStreamCaps {
                custom_max_fps: Some(120),
                custom_max_bitrate_mbps: None,
            },
        );

        let ui = Ui::new(worker, snapshot);
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));

        effect(move || {
            let mut slot = PROBE.lock().unwrap();
            slot.route = Some(ui.route.get());
            slot.overlay = ui.overlay.get();
            slot.diag_focus_peer = ui.diag_focus_peer.get();
            slot.inspector_peer = ui.selected_inspector_peer.get();
            slot.inspector_subpage = Some(ui.inspector_subpage.get());
        });

        let relay_id_open = relay_id.clone();
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__close_overlay", move || {
                ui.close_overlay();
            }))
            .child(driver_button("__open_relay_inspector", move || {
                ui.open_device_options(relay_id_open.clone(), false);
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1280.0), Points(860.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<Win11DailyHarness>());
    let home = core.commit().expect("Win11 Daily mounted");

    // 3a. Visual peer shows 144 Hz badge & screen stream button; headless peer shows neither.
    assert!(has_text(&home.items, "Desk-Relay"));
    assert!(has_text(&home.items, "Build-Headless"));
    assert!(has_text(&home.items, "144 Hz"));
    assert!(has_accessible_view(&home.items, "进入 Desk-Relay 桌面画面"));
    assert!(
        !has_text(&home.items, "120 Hz"),
        "headless peer must not display Hz badge"
    );
    assert!(
        !has_accessible_view(&home.items, "进入 Build-Headless 桌面画面"),
        "headless peer must not expose screen stream trigger"
    );

    // 3b. Clicking relay warning pill opens single-peer Diag instead of jumping to Settings.
    let relay_pill = find_accessible_view_matching(&home.items, |lbl| {
        lbl.starts_with("查看连接诊断：") && (lbl.contains("中继") || lbl.contains("中转"))
    });
    let _ = press(&mut core, relay_pill);
    {
        let probe = PROBE.lock().unwrap();
        assert_eq!(probe.overlay, Some(Overlay::Diag));
        assert_eq!(probe.diag_focus_peer.as_deref(), Some(relay_id.as_str()));
        assert_eq!(
            probe.route,
            Some(Route::Devices),
            "relay warning pill must open peer diag, not navigate to Settings"
        );
    }

    // Dismiss Diag overlay before testing Inspector tri-state.
    let close_overlay_btn = find_accessible_view(&home.items, "__close_overlay");
    let _ = press(&mut core, close_overlay_btn);

    // 3c. Inspector Main -> Inbound (5 toggles) -> Governance (preferred relay + management) -> Close resets Main.
    let open_insp_btn = find_accessible_view(&home.items, "__open_relay_inspector");
    let insp_main = press(&mut core, open_insp_btn);
    assert_eq!(
        PROBE.lock().unwrap().inspector_subpage,
        Some(InspectorSubpage::Main)
    );
    let inbound_entry = find_accessible_view(&insp_main, "此设备对本机的权限");
    let insp_inbound = press(&mut core, inbound_entry);
    assert_eq!(
        PROBE.lock().unwrap().inspector_subpage,
        Some(InspectorSubpage::Inbound)
    );
    for toggle_label in [
        "允许此设备共享键鼠",
        "允许此设备观看本机屏幕",
        "允许此设备通用剪贴板",
        "允许此设备跨设备通知",
        "允许此设备向本机发送文件",
    ] {
        assert!(
            has_accessible_view(&insp_inbound, toggle_label),
            "expected inbound permission toggle `{toggle_label}`"
        );
    }

    let back_to_main = find_press_node(&insp_inbound, "← 返回设备选项");
    let insp_main_2 = press(&mut core, back_to_main);
    assert_eq!(
        PROBE.lock().unwrap().inspector_subpage,
        Some(InspectorSubpage::Main)
    );
    let gov_entry = find_accessible_view(&insp_main_2, "高级权限与成员治理");
    let insp_gov = press(&mut core, gov_entry);
    assert_eq!(
        PROBE.lock().unwrap().inspector_subpage,
        Some(InspectorSubpage::Governance)
    );
    assert!(has_accessible_view(&insp_gov, "设为优先中继"));
    assert!(has_text(&insp_gov, "撤销访问并移除此设备"));

    // Closing Inspector from Governance must reset inspector_subpage back to Main.
    let close_insp = find_accessible_view(&insp_gov, "关闭设备检视栏");
    let _ = press(&mut core, close_insp);
    {
        let probe = PROBE.lock().unwrap();
        assert_eq!(probe.inspector_peer, None);
        assert_eq!(probe.inspector_subpage, Some(InspectorSubpage::Main));
    }

    // 3d. Route::LocalHost single-card accordion reveals real subprefs & per-device allowlist toggles.
    let local_nav = find_accessible_view(&home.items, "本机协作");
    let local_page = press(&mut core, local_nav);
    assert!(has_text(&local_page, "本机协作"));

    let expand_kvm = find_accessible_view(&local_page, "展开共享键鼠选项");
    let kvm_open = press(&mut core, expand_kvm);
    assert!(has_text(&kvm_open, "锁屏时同步锁定其他设备"));
    assert!(has_accessible_view(&kvm_open, "允许 Desk-Relay 使用此能力"));

    let expand_stream = find_accessible_view(&local_page, "展开远程桌面选项");
    let stream_open = press(&mut core, expand_stream);
    assert!(has_text(&stream_open, "被观看时自动静音本机扬声器"));
    assert!(has_accessible_view(
        &stream_open,
        "允许 Desk-Relay 使用此能力"
    ));
}

// ============================================================================
// 4. Win11 Settings + Sticky Commit Bar + Leave Guard + Probe Gate + LocalServices
// ============================================================================

#[test]
fn win11_settings_sticky_commit_bar_leave_guard_probe_gate_and_local_services() {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct SettingsProbeState {
        route: Option<Route>,
        net_policy_dirty: bool,
        pending_leave_route: Option<Route>,
    }

    static PROBE: Mutex<SettingsProbeState> = Mutex::new(SettingsProbeState {
        route: None,
        net_policy_dirty: false,
        pending_leave_route: None,
    });
    static SETTINGS_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> =
        Mutex::new(None);

    #[component]
    fn Win11SettingsHarness() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *SETTINGS_ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });

        let mut policy = NetworkAccessPolicy::default_official();
        let mut caps = BTreeSet::new();
        caps.insert(CustomNodeCapability::DataRelay);
        policy.custom_nodes.push(CustomNodeSpec {
            id: "node-1".into(),
            url: "https://relay.saved.example".into(),
            label: Some("Saved Relay".into()),
            auth_token: Some(LocalApiSecret::from("saved-secret-token".to_owned())),
            capabilities: caps,
        });
        policy.data_relays.insert(
            0,
            DataRelayRule::ExternalRelay {
                url: "https://relay.saved.example".into(),
                enabled: true,
            },
        );

        let local_node = NodeId::from_bytes([21; 32]);
        let snapshot = Snapshot {
            stage: Stage::Ready,
            administrator: true,
            holds_genesis: true,
            devices: vec![crate::node::Device {
                id: local_node.to_string(),
                display_name: Some("Win11-Admin".into()),
                own: true,
                administrator: true,
            }],
            host_features: Some(HostFeaturesSnapshot {
                local_acl: Some(make_local_acl_all_enabled(local_node)),
                remote_acl: None,
                serve_rules: None,
                forward_rules: None,
                guests: None,
                network_policy: Some(NetworkPolicySnapshotDto::from_policy(&policy, true)),
                local_network_prefs: None,
                daily_subprefs: None,
                web_origins: Vec::new(),
                web_trust_roots_pem: Vec::new(),
                terminal_provider: Some(TerminalProviderConfigDto {
                    directory: String::new(),
                    distribution: Some("Ubuntu-24.04".into()),
                    enabled: true,
                }),
            }),
            terminal_environments: Some(TerminalEnvironmentsDto {
                platform: "windows".into(),
                distributions: vec!["Ubuntu-24.04".into(), "Debian".into()],
                tmux_available: true,
                version: Some("tmux 3.4".into()),
                active_user_session: true,
            }),
            ..Default::default()
        };

        let ui = Ui::new(worker, snapshot);
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.dev_lens_enabled.set(true);
        ui.navigate(Route::SettingsPage(SettingsSheetPage::Relay));

        effect(move || {
            let mut slot = PROBE.lock().unwrap();
            slot.route = Some(ui.route.get());
            slot.net_policy_dirty = ui.net_policy_dirty.get();
            slot.pending_leave_route = ui.pending_leave_route.get();
        });

        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__nav_devices", move || {
                ui.navigate(Route::Devices);
            }))
            .child(driver_button("__goto_local_services", move || {
                ui.net_policy_dirty.set(false);
                ui.force_navigate(Route::SettingsPage(SettingsSheetPage::LocalServices));
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1280.0), Points(860.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<Win11SettingsHarness>());
    let relay_page = core.commit().expect("Win11 Settings Relay page mounted");

    // 4a. Zero third-party "官方" mislabeling across EMQX / Ergo / Google / Cloudflare.
    assert!(has_text(&relay_page.items, "EMQX 节点"));
    assert!(has_text(&relay_page.items, "Ergo 节点"));
    assert!(has_text(&relay_page.items, "Cloudflare STUN"));
    for item in &relay_page.items {
        if let MountItem::Text { text, .. } = item {
            let lower = text.text.to_ascii_lowercase();
            let mentions_third_party = lower.contains("emqx")
                || lower.contains("ergo")
                || lower.contains("google")
                || lower.contains("cloudflare");
            if mentions_third_party {
                assert!(
                    !text.text.contains("官方"),
                    "third-party node text must never be labeled 官方: {}",
                    text.text
                );
            }
        }
    }

    // 4b. Editing network policy marks net_policy_dirty == true and shows Sticky Commit Bar.
    let rule_switch = find_accessible_view(&relay_page.items, "启用数据中继 成员协助中继");
    let dirty_patch = press(&mut core, rule_switch);
    assert!(PROBE.lock().unwrap().net_policy_dirty);
    assert!(has_text(
        &dirty_patch,
        "接入策略有未保存更改，保存后将同步至全网成员。"
    ));
    assert!(has_text(&dirty_patch, "保存并生效"));
    assert!(has_text(&dirty_patch, "放弃修改"));

    // 4c. Calling ui.navigate(Route::Devices) while dirty triggers pending_leave_route confirmation dialog.
    let nav_devices_btn = find_accessible_view(&relay_page.items, "__nav_devices");
    let leave_dialog = press(&mut core, nav_devices_btn);
    {
        let probe = PROBE.lock().unwrap();
        assert_eq!(probe.pending_leave_route, Some(Route::Devices));
        assert_eq!(
            probe.route,
            Some(Route::SettingsPage(SettingsSheetPage::Relay)),
            "dirty policy must block immediate navigation instead of silently discarding edits"
        );
    }
    assert!(has_text(&leave_dialog, "放弃未保存的网络策略更改？"));
    assert!(has_text(&leave_dialog, "继续编辑"));
    assert!(has_text(&leave_dialog, "放弃并离开"));

    // Click "继续编辑" keeps dirty state and clears pending_leave_route.
    let keep_editing = find_press_node(&leave_dialog, "继续编辑");
    let _ = press(&mut core, keep_editing);
    {
        let probe = PROBE.lock().unwrap();
        assert_eq!(probe.pending_leave_route, None);
        assert!(probe.net_policy_dirty);
    }

    // 4d. Custom server add dialog disables "添加服务器" until probe passes.
    let add_btn = if has_text(&dirty_patch, "添加服务器…") {
        find_press_node(&dirty_patch, "添加服务器…")
    } else {
        find_press_node(&relay_page.items, "添加服务器…")
    };
    let add_dialog = press(&mut core, add_btn);
    assert!(has_text(&add_dialog, "添加自定义服务器"));
    let save_new = find_accessible_view(&add_dialog, "添加服务器");
    assert!(
        is_disabled(&add_dialog, save_new),
        "'添加服务器' must be disabled until probe succeeds"
    );
    let cancel_add = find_press_node(&add_dialog, "取消");
    let _ = press(&mut core, cancel_add);

    // 4e. Editing saved node with blank token and probing preserves auth_token: None (reuses saved token).
    let edit_saved_btn = if has_text(&dirty_patch, "编辑") {
        find_press_node(&dirty_patch, "编辑")
    } else {
        find_press_node(&relay_page.items, "编辑")
    };
    let edit_dialog = press(&mut core, edit_saved_btn);
    assert!(has_text(&edit_dialog, "编辑自定义服务器"));
    let probe_saved_btn = find_press_node(&edit_dialog, "探测节点能力");
    let _ = drain_actions(&SETTINGS_ACTIONS);
    let _ = press(&mut core, probe_saved_btn);
    let probe_actions = drain_actions(&SETTINGS_ACTIONS);
    assert!(
        probe_actions.iter().any(|act| matches!(
            act,
            Action::ProbeCustomNode {
                url,
                auth_token: None
            } if url == "https://relay.saved.example"
        )),
        "re-probing saved node with empty token must send auth_token: None (got {} actions)",
        probe_actions.len()
    );
    let cancel_edit = find_press_node(&edit_dialog, "取消");
    let _ = press(&mut core, cancel_edit);

    // 4f. LocalServices terminal environment card exposes NO private directory input.
    let goto_local_svc = find_accessible_view(&relay_page.items, "__goto_local_services");
    let local_svc_page = press(&mut core, goto_local_svc);
    assert!(has_text(
        &local_svc_page,
        "默认复用用户系统 tmux，无需配置私有目录。"
    ));
    assert!(has_text(&local_svc_page, "Ubuntu-24.04"));
    assert!(
        !local_svc_page
            .iter()
            .any(|item| matches!(item, MountItem::Input { .. })),
        "LocalServices terminal environment card must not expose any private directory input"
    );
}

// ============================================================================
// 5. Win11 Dev v18 Five-Layer Workbench + 344px SplitView Drawers
// ============================================================================

#[cfg(feature = "host-runtime")]
#[test]
fn win11_dev_v18_five_layers_and_344px_splitview_drawers() {
    static DEV_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> =
        Mutex::new(None);

    let prod_ep = crate::links::tests::test_peer(31);
    let prod_id = prod_ep.to_string();

    #[component]
    fn Win11DevHarness() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *DEV_ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });

        let network = crate::links::tests::test_network(30);
        let local_ep = crate::links::tests::test_peer(30);
        let prod_ep = crate::links::tests::test_peer(31);
        let offline_ep = crate::links::tests::test_peer(32);

        let local_id = local_ep.to_string();
        let prod_id = prod_ep.to_string();
        let offline_id = offline_ep.to_string();

        let local_node: NodeId = local_id.parse().unwrap();
        let prod_node: NodeId = prod_id.parse().unwrap();

        let mut workspaces = BTreeMap::new();
        workspaces.insert(
            prod_id.clone(),
            TerminalPeerWorkspaces {
                loading: false,
                workspaces: vec!["api-dev".into()],
                error: None,
            },
        );

        let snapshot = Snapshot {
            stage: Stage::Ready,
            administrator: true,
            holds_genesis: true,
            devices: vec![
                crate::node::Device {
                    id: local_id,
                    display_name: Some("Win11-DevBox".into()),
                    own: true,
                    administrator: true,
                },
                crate::node::Device {
                    id: prod_id.clone(),
                    display_name: Some("Prod-GPU".into()),
                    own: false,
                    administrator: false,
                },
                crate::node::Device {
                    id: offline_id,
                    display_name: Some("Archive-Box".into()),
                    own: false,
                    administrator: false,
                },
            ],
            terminal_workspaces: workspaces,
            web_origins: vec!["http://127.0.0.1:3000".into()],
            terminal_provider: Some(TerminalProviderConfigDto {
                directory: String::new(),
                distribution: Some("Ubuntu-24.04".into()),
                enabled: true,
            }),
            terminal_environments: Some(TerminalEnvironmentsDto {
                platform: "windows".into(),
                distributions: vec!["Ubuntu-24.04".into()],
                tmux_available: true,
                version: Some("tmux 3.4".into()),
                active_user_session: true,
            }),
            host_features: Some(HostFeaturesSnapshot {
                local_acl: Some(make_local_acl_all_enabled(local_node)),
                remote_acl: Some(RemoteAclSnapshot {
                    subject: local_node,
                    services: vec![
                        remote_acl_row(prod_node, AclService::Terminal, true, true, true),
                        remote_acl_row(prod_node, AclService::TcpForward, true, true, true),
                        remote_acl_row(prod_node, AclService::Web, true, true, true),
                    ],
                }),
                serve_rules: Some(vec![ServeRuleSummary {
                    id: "serve-1".into(),
                    name: "Local API".into(),
                    protocol: ServeRuleProtocol::Tcp,
                    target: "127.0.0.1:8080".parse().unwrap(),
                    enabled: true,
                    master_enabled: true,
                    allowed_peers: Vec::new(),
                }]),
                forward_rules: Some(vec![LocalApiForwardEntryDto {
                    id: "fwd-pg".into(),
                    peer: prod_node,
                    bind_addr: "127.0.0.1:5432".into(),
                    target: "127.0.0.1:5432".into(),
                    protocol: "tcp".into(),
                    last_error: Some("端口 5432 已被占用".into()),
                }]),
                guests: Some(Vec::new()),
                network_policy: Some(NetworkPolicySnapshotDto::from_policy(
                    &NetworkAccessPolicy::default_official(),
                    true,
                )),
                local_network_prefs: None,
                daily_subprefs: None,
                web_origins: vec!["http://127.0.0.1:3000".into()],
                web_trust_roots_pem: Vec::new(),
                terminal_provider: Some(TerminalProviderConfigDto {
                    directory: String::new(),
                    distribution: Some("Ubuntu-24.04".into()),
                    enabled: true,
                }),
            }),
            links: crate::links::Snapshot::from_test_parts(
                Some(MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer: prod_ep,
                        display_name: Some("Prod-GPU".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-prod".into()),
                            paths: vec![MemberLinkPath {
                                id: "lan-prod".into(),
                                kind: MemberPathKind::Direct,
                                selected: true,
                                address_scope: Some(miocube_native::AddressScope::PrivateLan),
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(4_000),
                                    lost_packets: Some(0),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                }),
                None,
            ),
            ..Default::default()
        };

        let ui = Ui::new(worker, snapshot);
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.dev_lens_enabled.set(true);
        ui.dev_secondary_launcher.set(DevSecondaryLauncher::VsCode);
        ui.dev_web_bookmarks.set(vec![DevWebBookmark {
            id: "bm-grafana".into(),
            peer: prod_id.clone(),
            title: "Grafana".into(),
            url: "http://127.0.0.1:3000".into(),
        }]);
        ui.navigate(Route::Dev);

        let pid_peer_drawer = prod_id.clone();
        let pid_new_sess = prod_id.clone();

        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__launcher_custom", move || {
                ui.dev_secondary_launcher.set(DevSecondaryLauncher::Custom {
                    label: "Neovim".into(),
                    template: "ssh -p {port} 127.0.0.1".into(),
                });
            }))
            .child(driver_button("__launcher_hidden", move || {
                ui.dev_secondary_launcher.set(DevSecondaryLauncher::Hidden);
            }))
            .child(driver_button("__drawer_peer", move || {
                ui.dev_drawer
                    .set(Some(DevDrawer::Peer(pid_peer_drawer.clone())));
            }))
            .child(driver_button("__drawer_new_session", move || {
                ui.dev_drawer
                    .set(Some(DevDrawer::NewSession(Some(pid_new_sess.clone()))));
            }))
            .child(driver_button("__drawer_local_terminal", move || {
                ui.dev_drawer.set(Some(DevDrawer::LocalTerminal));
            }))
            .child(driver_button("__drawer_local_ports", move || {
                ui.dev_drawer.set(Some(DevDrawer::LocalPorts));
            }))
            .child(driver_button("__drawer_local_guests", move || {
                ui.dev_drawer.set(Some(DevDrawer::LocalGuests));
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1280.0), Points(900.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<Win11DevHarness>());
    let dev = core.commit().expect("Win11 Dev v18 mounted");

    // Header + L1 pure inbound 3-tile strip.
    assert!(has_text(&dev.items, "远程开发"));
    assert!(has_text(&dev.items, "远程终端"));
    assert!(has_text(&dev.items, "本机开放端口"));
    assert!(has_text(&dev.items, "访客链接"));

    // L2 static peer nameplate card (no eyebrow, secondary launcher tracks VsCode / Custom / Hidden).
    assert!(has_text(&dev.items, "Prod-GPU"));
    assert!(has_text(&dev.items, "终端"));
    assert!(has_accessible_view(&dev.items, "使用 VS Code 连接 Prod-GPU"));
    assert!(!has_text(&dev.items, "服务器与开发机"));

    let custom_btn = find_accessible_view(&dev.items, "__launcher_custom");
    let after_custom = press(&mut core, custom_btn);
    assert!(has_accessible_view(
        &after_custom,
        "使用 Neovim 连接 Prod-GPU"
    ));

    let hidden_btn = find_accessible_view(&dev.items, "__launcher_hidden");
    let after_hidden = press(&mut core, hidden_btn);
    assert!(!has_accessible_view(
        &after_hidden,
        "使用 Neovim 连接 Prod-GPU"
    ));
    assert!(!has_accessible_view(
        &after_hidden,
        "使用 VS Code 连接 Prod-GPU"
    ));

    // L3 standalone 会话 card + 2-step kill ("结束会话 api-dev" -> "确认结束").
    assert!(has_text(&dev.items, "会话"));
    assert!(has_text(&dev.items, "api-dev"));
    let _ = drain_actions(&DEV_ACTIONS);
    let kill_step1 = find_accessible_view(&dev.items, "结束会话 api-dev");
    let confirm_patch = press(&mut core, kill_step1);
    assert!(has_text(&confirm_patch, "确认结束"));
    assert!(
        drain_actions(&DEV_ACTIONS).is_empty(),
        "first click must only arm 2-step kill confirmation"
    );
    let kill_step2 = find_accessible_view(&confirm_patch, "确认结束会话 api-dev");
    let _ = press(&mut core, kill_step2);
    let kill_actions = drain_actions(&DEV_ACTIONS);
    assert!(
        kill_actions.iter().any(|act| matches!(
            act,
            Action::EndTerminalWorkspace { peer, workspace }
                if peer == &prod_id && workspace == "api-dev"
        )),
        "expected Action::EndTerminalWorkspace after 2-step confirm (got {} actions)",
        kill_actions.len()
    );

    // L4 left 端口映射 (inline last_error alert + Switch) & L4 right 快速内网服务 (Omnibar + bookmarks without ★).
    assert!(has_text(&dev.items, "端口映射"));
    assert!(has_text_containing(&dev.items, "端口 5432 已被占用"));
    assert!(has_accessible_view(&dev.items, "切换端口映射"));

    assert!(has_text(&dev.items, "快速内网服务"));
    assert!(has_text(&dev.items, "Grafana"));
    assert!(
        !has_text_containing(&dev.items, "★"),
        "Dev v18 bookmarks must use monogram icons without ★"
    );

    let omni_input = find_accessible_view(&dev.items, "内网服务地址");
    let _ = type_text(&mut core, omni_input, ":3000");
    let omni_go = find_accessible_view(&dev.items, "经选定节点打开内网服务");
    let _ = drain_actions(&DEV_ACTIONS);
    let _ = press(&mut core, omni_go);
    let web_actions = drain_actions(&DEV_ACTIONS);
    assert!(
        web_actions.iter().any(|act| matches!(
            act,
            Action::OpenWebProxy { peer, url }
                if peer == &prod_id && url == "http://127.0.0.1:3000"
        )),
        "expected Action::OpenWebProxy from Omnibar (got {} actions)",
        web_actions.len()
    );

    // L5 collapsed offline section.
    assert!(has_text_containing(
        &dev.items,
        "离线或未开放开发服务 (1)"
    ));
    assert!(has_text_containing(&dev.items, "Archive-Box"));

    // 344px Win11 SplitView drawers: Peer, NewSession, LocalTerminal, LocalPorts, LocalGuests.
    let d_peer = press(&mut core, find_accessible_view(&dev.items, "__drawer_peer"));
    assert!(has_text(&d_peer, "Prod-GPU"));
    assert!(has_text(&d_peer, "会话 (1/16)"));
    assert!(has_accessible_view(&d_peer, "接回会话 api-dev"));
    assert!(has_accessible_view(&d_peer, "新会话名"));

    let d_new = press(
        &mut core,
        find_accessible_view(&dev.items, "__drawer_new_session"),
    );
    assert!(has_accessible_view(&d_new, "会话名称"));
    assert!(has_text_containing(&d_new, "会话名称"));
    assert!(has_text(&d_new, "新建并打开"));

    let d_term = press(
        &mut core,
        find_accessible_view(&dev.items, "__drawer_local_terminal"),
    );
    assert!(has_accessible_view(&d_term, "允许远程终端与会话"));
    assert!(has_text(&d_term, "Ubuntu-24.04"));
    assert!(has_text_containing(&d_term, "按成员放行"));

    let d_ports = press(
        &mut core,
        find_accessible_view(&dev.items, "__drawer_local_ports"),
    );
    assert!(has_text_containing(&d_ports, "TCP / UDP 回环白名单"));
    assert!(has_text_containing(&d_ports, "本机内网网页源站"));
    assert!(has_text(&d_ports, "http://127.0.0.1:3000"));

    let d_guests = press(
        &mut core,
        find_accessible_view(&dev.items, "__drawer_local_guests"),
    );
    assert!(has_text(&d_guests, "签发限时访客链接"));
    assert!(has_text(&d_guests, "生成访客链接"));
}

// ============================================================================
// 6. Diagnostics: ReprobeMemberDirect Dispatch & Sanitized Checkup Summary
// ============================================================================

#[cfg(feature = "host-runtime")]
#[test]
fn win11_diag_reprobe_member_direct_and_sanitized_checkup_summary() {
    static DIAG_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> =
        Mutex::new(None);
    static SUMMARY_OUT: Mutex<String> = Mutex::new(String::new());

    let peer_ep = crate::links::tests::test_peer(41);
    let peer_id = peer_ep.to_string();

    #[component]
    fn Win11DiagHarness() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *DIAG_ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });

        let network = crate::links::tests::test_network(40);
        let local_ep = crate::links::tests::test_peer(40);
        let peer_ep = crate::links::tests::test_peer(41);
        let local_id = local_ep.to_string();
        let peer_id = peer_ep.to_string();

        let snapshot = Snapshot {
            stage: Stage::Ready,
            devices: vec![
                crate::node::Device {
                    id: local_id,
                    display_name: Some("Win11-DiagHost".into()),
                    own: true,
                    administrator: true,
                },
                crate::node::Device {
                    id: peer_id.clone(),
                    display_name: Some("Studio-Mac".into()),
                    own: false,
                    administrator: false,
                },
            ],
            links: crate::links::Snapshot::from_test_parts(
                Some(MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer: peer_ep,
                        display_name: Some("Studio-Mac".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-diag-relay".into()),
                            paths: vec![MemberLinkPath {
                                id: "relay-1".into(),
                                kind: MemberPathKind::Relay,
                                selected: true,
                                address_scope: None,
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(168_000),
                                    lost_packets: Some(0),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                }),
                None,
            ),
            ..Default::default()
        };

        let ui = Ui::new(worker, snapshot);
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.open_diag(Some(peer_id));

        let raw_base = "relay=https://relay.example.com/?token=SUPER_SECRET_TOKEN_999\n\
                        Authorization: Bearer LEAK_ME_TOKEN\n\
                        invite=miocube://join/SECRET_INVITE_CODE";
        *SUMMARY_OUT.lock().unwrap() =
            crate::diag_slots::format_checkup_clipboard_summary(ui, raw_base);

        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1280.0), Points(860.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<Win11DiagHarness>());
    let mounted = core.commit().expect("Win11 Diag sheet mounted");

    // Primary causal action for a relayed peer is DiagActionKind::ReprobeMemberDirect ("重新尝试直连").
    assert!(has_text(&mounted.items, "重新尝试直连"));
    let _ = drain_actions(&DIAG_ACTIONS);
    let reprobe_btn = find_press_node(&mounted.items, "重新尝试直连");
    let _ = press(&mut core, reprobe_btn);

    let actions = drain_actions(&DIAG_ACTIONS);
    assert!(
        actions.iter().any(|act| matches!(
            act,
            Action::ReprobeMemberDirect { peer_id: got } if got == &peer_id
        )),
        "expected Action::ReprobeMemberDirect for relayed peer (got {} actions)",
        actions.len()
    );

    // format_checkup_clipboard_summary includes causal conclusion and strictly redacts sensitive tokens.
    let summary = SUMMARY_OUT.lock().unwrap().clone();
    assert!(summary.contains("诊断视角："));
    assert!(summary.contains("因果结论："));
    assert!(summary.contains("已通过中转连接 Studio-Mac（168ms）"));
    assert!(summary.contains("原因说明："));
    assert!(summary.contains("token=[已隐藏]"));
    assert!(summary.contains("Authorization: [已隐藏]"));
    assert!(summary.contains("[已隐藏链接]"));
    for secret in [
        "SUPER_SECRET_TOKEN_999",
        "LEAK_ME_TOKEN",
        "SECRET_INVITE_CODE",
    ] {
        assert!(
            !summary.contains(secret),
            "diagnostic summary leaked sensitive token `{secret}`:\n{summary}"
        );
    }
}

#[test]
fn ui_v4_policy_save_guard_ignores_stale_error_and_commits_on_revision() {
    let mut guard = crate::PolicySaveGuard::default();
    assert!(!guard.in_flight);
    guard.begin(5, Some("1:stale network error".to_owned()));
    assert!(guard.in_flight);
    // Pre-existing stale error must NOT unlock in-flight save.
    assert!(!guard.failed(Some("1:stale network error")));
    assert!(guard.in_flight);
    // Same revision must NOT commit.
    assert!(!guard.committed(5));
    assert!(guard.in_flight);
    // New error (different seq even with same text) unlocks without committing.
    assert!(guard.failed(Some("2:stale network error")));
    assert!(!guard.in_flight);

    // Next attempt commits when revision advances.
    guard.begin(5, Some("2:stale network error".to_owned()));
    assert!(guard.committed(6));
    assert!(!guard.in_flight);
}

fn make_test_worker(
    slot: &'static Mutex<Option<UnboundedReceiver<crate::node::Submission>>>,
) -> Worker {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    *slot.lock().unwrap() = Some(receiver);
    Worker {
        sender,
        state: Arc::new(Mutex::new(Snapshot::default())),
        #[cfg(all(windows, feature = "host-runtime"))]
        active_client: Default::default(),
    }
}

fn ready_local_snapshot() -> Snapshot {
    let local_id = NodeId::from_bytes([11u8; 32]).to_string();
    Snapshot {
        stage: Stage::Ready,
        administrator: true,
        holds_genesis: true,
        devices: vec![crate::node::Device {
            id: local_id,
            display_name: Some("Win11-Test".into()),
            own: true,
            administrator: true,
        }],
        ..Default::default()
    }
}

#[test]
fn ui_v4_back_action_z_order_and_one_shot_secret_survival() {
    use crate::{BackAction, DevDrawer, InspectorSubpage, Overlay, Route};

    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
    static RESULT_OK: Mutex<bool> = Mutex::new(false);

    #[component]
    fn BackActionHarness() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| make_test_worker(&ACTIONS));
        let mut snap = ready_local_snapshot();
        let secret_id = miocube_types::DigestId::from_bytes([7u8; 32]);
        snap.one_shot_secret = Some(crate::node::OneShotSecret::new(
            crate::node::OneShotSecretKind::Guest,
            secret_id,
            LocalApiSecret::from("miocube://guest/TEST_ONE_SHOT_SECRET".to_owned()),
        ));
        let ui = Ui::new(worker, snap.clone());

        // 1. M-P0-2: cached_one_shot_secret survives repeated reads + snapshot heartbeats.
        let first = ui.cached_one_shot_secret(Some(crate::node::OneShotSecretKind::Guest));
        let second = ui.cached_one_shot_secret(Some(crate::node::OneShotSecretKind::Guest));
        assert!(first.is_some());
        assert_eq!(
            first.as_ref().map(|(id, _, s)| (*id, s.as_str().to_owned())),
            second
                .as_ref()
                .map(|(id, _, s)| (*id, s.as_str().to_owned())),
        );
        assert!(
            ui.cached_one_shot_secret(Some(crate::node::OneShotSecretKind::Precode))
                .is_none()
        );

        // Snapshot heartbeat with same receipt keeps cached secret intact.
        let mut hb = snap.clone();
        hb.message = "heartbeat".into();
        ui.apply_snapshot(hb);
        assert!(
            ui.cached_one_shot_secret(Some(crate::node::OneShotSecretKind::Guest))
                .is_some()
        );

        // Explicit clear removes cache immediately and dispatches Action::ClearOneShotSecret.
        ui.clear_one_shot_secret();
        assert!(ui.one_shot_secret_cache.get_untracked().is_none());
        assert!(
            ui.cached_one_shot_secret(Some(crate::node::OneShotSecretKind::Guest))
                .is_none()
        );

        // 2. M-P0-5: back_action Z-order: Overlay > DevDrawer > InspectorSubpage > Route.
        ui.route.set(Route::Dev);
        ui.inspector_subpage.set(InspectorSubpage::Inbound);
        ui.dev_drawer.set(Some(DevDrawer::LocalPorts));
        ui.overlay.set(Some(Overlay::Diag));
        assert_eq!(ui.back_action(), Some(BackAction::CloseOverlay));

        ui.overlay.set(None);
        assert_eq!(ui.back_action(), Some(BackAction::CloseDevDrawer));

        ui.dev_drawer.set(None);
        assert_eq!(ui.back_action(), Some(BackAction::InspectorMain));

        // RelayFromDiag preserves original return route across dirty-leave confirmation.
        ui.settings_relay_return_route.set(Some(Route::Dev));
        ui.route
            .set(Route::SettingsPage(crate::SettingsSheetPage::RelayFromDiag));
        ui.net_policy_dirty.set(true);
        assert!(ui.execute_back_action(Some(BackAction::RelayFromDiag)));
        assert_eq!(ui.pending_leave_route.get_untracked(), Some(Route::Dev));
        assert_eq!(
            ui.settings_relay_return_route.get_untracked(),
            Some(Route::Dev)
        );
        ui.net_policy_dirty.set(false);
        ui.pending_leave_route.set(None);
        assert!(ui.execute_back_action(Some(BackAction::RelayFromDiag)));
        assert_eq!(ui.route.get_untracked(), Route::Dev);
        assert_eq!(ui.overlay.get_untracked(), Some(Overlay::Diag));
        assert_eq!(ui.settings_relay_return_route.get_untracked(), None);
        ui.overlay.set(None);

        // Navigating away from Route::Devices resets inspector_subpage.
        ui.route.set(Route::Devices);
        ui.inspector_subpage.set(InspectorSubpage::Inbound);
        ui.force_navigate(Route::Settings);
        assert_eq!(ui.inspector_subpage.get_untracked(), InspectorSubpage::Main);

        // Stage::Removed force-clears net_policy_dirty & pending_leave_route.
        ui.net_policy_dirty.set(true);
        ui.pending_leave_route.set(Some(Route::Devices));
        let mut removed = snap;
        removed.stage = Stage::Removed;
        ui.apply_snapshot(removed);
        assert!(!ui.net_policy_dirty.get_untracked());
        assert_eq!(ui.pending_leave_route.get_untracked(), None);

        *RESULT_OK.lock().unwrap() = true;
        view()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(800.0), Points(600.0)));
    core.mount_root(&element::Root::of::<BackActionHarness>());
    let _ = core.commit().expect("mounted");
    assert!(*RESULT_OK.lock().unwrap());
    let actions = drain_actions(&ACTIONS);
    assert!(
        actions.iter().any(|a| matches!(a, Action::ClearOneShotSecret)),
        "clear_one_shot_secret must dispatch Action::ClearOneShotSecret"
    );
}

#[test]
fn win11_settings_theme_switch_preserves_appearance_expander_and_name_edit() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
    static EXPANDED_AFTER: Mutex<Option<(bool, bool, String)>> = Mutex::new(None);

    #[component]
    fn SettingsThemeHarness() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| make_test_worker(&ACTIONS));
        let snap = ready_local_snapshot();
        let ui = Ui::new(worker, snap);
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.route.set(crate::Route::Settings);
        ui.settings_appearance_expanded.set(true);
        ui.settings_editing_name.set(true);
        ui.settings_name_draft.set("My-Workstation".to_owned());

        let toggle_theme = driver_button("driver:switch-dark", move || {
            let mut next = ThemeConfig::default();
            next.appearance = AppearanceMode::Dark;
            ui.set_theme_config(next);
            *EXPANDED_AFTER.lock().unwrap() = Some((
                ui.settings_appearance_expanded.get_untracked(),
                ui.settings_editing_name.get_untracked(),
                ui.settings_name_draft.get_untracked(),
            ));
        });

        view()
            .flex_col()
            .w_full()
            .h_full()
            .child(toggle_theme)
            .child(ui.screen_region())
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1280.0), Points(860.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<SettingsThemeHarness>());
    let mounted = core.commit().expect("settings mounted");
    let switch_btn = find_accessible_view(&mounted.items, "driver:switch-dark");
    let _ = press(&mut core, switch_btn);
    assert_eq!(
        *EXPANDED_AFTER.lock().unwrap(),
        Some((true, true, "My-Workstation".to_owned())),
        "switching theme must NOT collapse appearance expander or wipe device name draft"
    );
}

#[test]
fn win11_dev_drawer_inputs_survive_heartbeat_and_preserve_web_trust_roots() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);

    #[component]
    fn DevDrawerHarness() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| make_test_worker(&ACTIONS));
        let mut snap = ready_local_snapshot();
        let trust_pem = "-----BEGIN CERTIFICATE-----\nMIIFAKE\n-----END CERTIFICATE-----".to_owned();
        snap.web_origins = vec!["https://existing.internal:8443".to_owned()];
        snap.web_trust_roots_pem = vec![trust_pem.clone()];
        snap.host_features = Some(HostFeaturesSnapshot {
            web_origins: snap.web_origins.clone(),
            web_trust_roots_pem: vec![trust_pem],
            ..Default::default()
        });
        let ui = Ui::new(worker, snap.clone());
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.dev_lens_enabled.set(true);
        ui.route.set(crate::Route::Dev);
        ui.dev_drawer.set(Some(crate::DevDrawer::LocalPorts));

        let hb_snap = snap;
        let pulse = driver_button("driver:heartbeat", move || {
            let mut next = hb_snap.clone();
            next.message = "snapshot-heartbeat".into();
            ui.apply_snapshot(next);
        });

        view()
            .flex_col()
            .w_full()
            .h_full()
            .child(pulse)
            .child(ui.screen_region())
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1280.0), Points(860.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<DevDrawerHarness>());
    let mounted = core.commit().expect("dev drawer mounted");

    let origin_input_id = find_accessible_view(&mounted.items, "允许代理的源站");
    let _ = type_text(&mut core, origin_input_id, "https://127.0.0.1:9000");

    // Snapshot heartbeat MUST NOT delete/remount the active <input> node.
    let hb_btn = find_accessible_view(&mounted.items, "driver:heartbeat");
    let after_hb = press(&mut core, hb_btn);
    assert!(
        !after_hb
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == origin_input_id)),
        "M-P0-3 regression: snapshot heartbeat destroyed active Dev drawer <input>"
    );

    let _ = drain_actions(&ACTIONS);
    let add_origin_btn = find_press_node(&mounted.items, "添加");
    let after_add = press(&mut core, add_origin_btn);
    let actions = drain_actions(&ACTIONS);
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::ConfigureWebOrigins { origins, trust_roots_pem }
                if origins.iter().any(|o| o == "https://127.0.0.1:9000")
                    && trust_roots_pem.len() == 1
                    && trust_roots_pem[0].contains("MIIFAKE")
        )),
        "M-P1-11 regression: adding a Web origin must preserve existing web_trust_roots_pem (actions_len={}, after_add_texts={:?})",
        actions.len(),
        after_add
            .iter()
            .filter_map(|item| match item {
                MountItem::Text { text, .. } => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
}

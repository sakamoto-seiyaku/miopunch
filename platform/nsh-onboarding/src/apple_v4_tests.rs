//! Apple Sequoia (macOS Desktop) & iOS mobile viewport UI v4 regression tests (Wave 3 Track T2).
//!
//! Note: `crate::theme_v4::PlatformSkin` defines three variants (`FluentWin11`, `Material3Android`,
//! `AppleDesktop`); there is no distinct `PlatformSkin::AppleIos` enum variant. Apple iOS mobile
//! regression tests mount `PlatformSkin::AppleDesktop` at mobile viewport `390.0 × 844.0`.
#![cfg(test)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock},
};

#[cfg(feature = "host-runtime")]
use miocube_native::native_client::{
    MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks, MemberPathQuality,
};
#[cfg(feature = "host-runtime")]
use miocube_types::links::MemberPathKind;
use nsh_core::{ApproxTextEngine, Core, EventKind, EventPayload, MountItem, Points, Size};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::node::{
    AclService, AclServiceSummary, Action, CustomNodeCapability, CustomNodeProbeResult,
    CustomNodeProbeUiState, CustomNodeSpec, DataRelayRule, HostFeaturesSnapshot, LocalAclSnapshot,
    NetworkAccessPolicy, NetworkPolicySnapshotDto, RelayAuthProbeOutcome, RemoteAclServiceSummary,
    RemoteAclSnapshot, Snapshot, Stage, Worker,
};
use crate::theme_v4::{AccentPreset, AppearanceMode, PlatformSkin, ThemeConfig};
use crate::ui_refresh_tests::{find_accessible_view, find_input_config, press, with_local_member};
#[cfg(feature = "host-runtime")]
use crate::ui_refresh_tests::find_press_node;

use super::*;

const LOCAL_ID: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const PEER_ONE_ID: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
#[cfg(feature = "host-runtime")]
const PEER_TWO_ID: &str = "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";

const MAC_W: f32 = 1200.0;
const MAC_H: f32 = 760.0;
#[cfg(feature = "host-runtime")]
const IOS_W: f32 = 390.0;
#[cfg(feature = "host-runtime")]
const IOS_H: f32 = 844.0;

fn has_text(items: &[MountItem], expected: &str) -> bool {
    items
        .iter()
        .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AppleProbeState {
    overlay: Option<Overlay>,
    diag_focus_peer: Option<String>,
    net_policy_dirty: bool,
    dev_drawer: Option<DevDrawer>,
    toast_message: Option<String>,
}

fn attach_apple_probe(ui: Ui, slot: &'static Mutex<AppleProbeState>) {
    effect(move || {
        let mut s = slot.lock().expect("apple probe lock");
        s.overlay = ui.overlay.get();
        s.diag_focus_peer = ui.diag_focus_peer.get();
        s.net_policy_dirty = ui.net_policy_dirty.get();
        s.dev_drawer = ui.dev_drawer.get();
        s.toast_message = ui.toast_message.get();
    });
}

fn apple_driver_button(label: &'static str, on_press: impl Fn() + 'static) -> nsh_base::ButtonElement {
    nsh_base::button()
        .accessibility_label(Some(SharedString::from(label)))
        .size(px(1.0))
        .on_press(on_press)
}

#[cfg(feature = "host-runtime")]
fn has_text_containing(items: &[MountItem], needle: &str) -> bool {
    items
        .iter()
        .any(|item| matches!(item, MountItem::Text { text, .. } if text.text.contains(needle)))
}

#[cfg(feature = "host-runtime")]
fn find_accessible_view_prefix(items: &[MountItem], prefix: &str) -> u32 {
    items
        .iter()
        .find_map(|item| match item {
            MountItem::ViewProps { id, props, .. }
                if props
                    .accessibility
                    .label
                    .as_deref()
                    .is_some_and(|label| label.starts_with(prefix)) =>
            {
                Some(*id)
            }
            MountItem::AccessibilityLabel {
                id,
                label: Some(name),
            } if name.starts_with(prefix) => Some(*id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("accessible view with prefix `{prefix}`"))
}

fn is_node_disabled(items: &[MountItem], node: u32) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            MountItem::ViewProps { id, props, .. }
                if *id == node && props.accessibility.state.disabled
        )
    })
}

fn press_maybe(core: &mut Core<ApproxTextEngine>, node: u32) -> Vec<MountItem> {
    assert!(core.component_event(node, EventKind::Press, &EventPayload::None));
    core.commit().map(|commit| commit.items).unwrap_or_default()
}

fn type_text(core: &mut Core<ApproxTextEngine>, input_node: u32, value: &str) -> Vec<MountItem> {
    assert!(core.component_event(
        input_node,
        EventKind::ChangeText,
        &EventPayload::Text {
            text: value.into(),
            count: 1,
        }
    ));
    core.commit().map(|commit| commit.items).unwrap_or_default()
}

fn drain_actions(rx: &Mutex<Option<UnboundedReceiver<node::Submission>>>) -> Vec<Action> {
    let mut guard = rx.lock().expect("actions receiver lock");
    let Some(receiver) = guard.as_mut() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Ok(sub) = receiver.try_recv() {
        out.push(sub.action);
    }
    out
}

fn apple_base_snapshot(with_custom_node: bool) -> Snapshot {
    let mut policy = NetworkAccessPolicy::default_official();
    if with_custom_node {
        let mut caps = BTreeSet::new();
        caps.insert(CustomNodeCapability::DataRelay);
        policy.custom_nodes.push(CustomNodeSpec {
            id: "node-apple-custom".into(),
            url: "https://relay.custom.example".into(),
            label: Some("自建中继节点".into()),
            auth_token: None,
            capabilities: caps,
        });
        policy.data_relays.insert(
            0,
            DataRelayRule::ExternalRelay {
                url: "https://relay.custom.example".into(),
                enabled: true,
            },
        );
    }

    with_local_member(Snapshot {
        stage: Stage::Ready,
        display_name: Some("Studio Mac".into()),
        devices: vec![
            node::Device {
                id: LOCAL_ID.into(),
                display_name: Some("Studio Mac".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: PEER_ONE_ID.into(),
                display_name: Some("DevMac".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        holds_genesis: true,
        host_features: Some(HostFeaturesSnapshot {
            local_acl: Some(LocalAclSnapshot {
                provider: LOCAL_ID.parse().expect("valid local node id"),
                services: [
                    AclService::Files,
                    AclService::DesktopStream,
                    AclService::DesktopInput,
                    AclService::Clipboard,
                    AclService::Terminal,
                    AclService::TcpForward,
                    AclService::Web,
                ]
                .map(|service| AclServiceSummary {
                    service,
                    enabled: true,
                    supported: true,
                    active: None,
                    members_default_allow: true,
                    peer_rules: BTreeMap::new(),
                })
                .into(),
            }),
            remote_acl: Some(RemoteAclSnapshot {
                subject: LOCAL_ID.parse().expect("valid local node id"),
                services: [
                    AclService::Files,
                    AclService::DesktopStream,
                    AclService::Terminal,
                    AclService::TcpForward,
                    AclService::Web,
                ]
                .map(|service| RemoteAclServiceSummary {
                    provider: PEER_ONE_ID.parse().expect("valid peer node id"),
                    service,
                    enabled: Some(true),
                    supported: Some(true),
                    allowed: true,
                    members_default_allow: true,
                    peer_rules: BTreeMap::new(),
                    saved_revision: None,
                })
                .into(),
            }),
            network_policy: Some(NetworkPolicySnapshotDto::from_policy(&policy, true)),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[cfg(feature = "host-runtime")]
#[test]
fn apple_desktop_dev_v18_five_layers_and_apple_sheet_drawers_match_win11_contract() {
    static PROBE: Mutex<AppleProbeState> = Mutex::new(AppleProbeState {
        overlay: None,
        diag_focus_peer: None,
        net_policy_dirty: false,
        dev_drawer: None,
        toast_message: None,
    });
    static WORKER: OnceLock<Worker> = OnceLock::new();

    fn dev_snapshot_with_online_and_offline_peers() -> Snapshot {
        let network = links::tests::test_network(0);
        let peer1_ep = links::tests::test_peer(1);
        let mut snap = apple_base_snapshot(false);
        snap.devices.push(node::Device {
            id: PEER_TWO_ID.into(),
            display_name: Some("OfflineMini".into()),
            own: false,
            administrator: false,
        });
        snap.links = links::Snapshot::from_test_parts(
            Some(MemberLinks {
                network,
                peers: vec![MemberLink {
                    peer: peer1_ep,
                    display_name: Some("DevMac".into()),
                    session: Some(MemberLinkSession {
                        id: Some("sess-mac-lan".into()),
                        paths: vec![MemberLinkPath {
                            id: "lan-0".into(),
                            kind: MemberPathKind::Direct,
                            selected: true,
                            address_scope: Some(miocube_native::AddressScope::PrivateLan),
                            relay_via: None,
                            quality: MemberPathQuality {
                                rtt_us: Some(3_000),
                                lost_packets: Some(0),
                            },
                        }],
                    }),
                }],
                member_data_relay_enabled: true,
                member_data_relay_available: true,
            }),
            None,
        );
        snap
    }

    #[component]
    fn AppleDesktopDevWorkbench() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, dev_snapshot_with_online_and_offline_peers());
        ui.skin_override.set(Some(PlatformSkin::AppleDesktop));
        ui.dev_lens_enabled.set(true);
        ui.route.set(Route::Dev);
        attach_apple_probe(ui, &PROBE);
        ui.screen_region()
    }

    #[component]
    fn Win11DevParityReference() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, dev_snapshot_with_online_and_offline_peers());
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.dev_lens_enabled.set(true);
        ui.route.set(Route::Dev);
        ui.screen_region()
    }

    // 1. Mount AppleDesktop Dev v18 at 1200×760 and verify all 5 desktop layers.
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(MAC_W), Points(MAC_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AppleDesktopDevWorkbench>());
    let apple_dev = core.commit().expect("AppleDesktop Dev v18 render").items;

    let shared_layer_titles = [
        "远程开发",
        "远程终端",
        "本机开放端口",
        "访客链接",
        "DevMac",
        "会话",
        "端口映射",
        "快速内网服务",
    ];
    for expected in shared_layer_titles {
        assert!(
            has_text(&apple_dev, expected),
            "AppleDesktop Dev v18 missing expected layer text `{expected}`"
        );
    }
    assert!(
        has_text_containing(&apple_dev, "离线或未开放开发服务 (1)"),
        "AppleDesktop Dev v18 missing L5 collapsed offline bar"
    );

    // 2. Open DevDrawer::LocalTerminal inside `apple_sheet`.
    let local_term_sheet = press(&mut core, find_accessible_view(&apple_dev, "配置本机远程终端"));
    assert_eq!(PROBE.lock().unwrap().dev_drawer, Some(DevDrawer::LocalTerminal));
    assert!(
        has_text(&local_term_sheet, "本机远程终端"),
        "Apple sheet must render DevDrawer::LocalTerminal header"
    );
    let _ = press(&mut core, find_accessible_view(&local_term_sheet, "关闭"));
    assert_eq!(PROBE.lock().unwrap().dev_drawer, None);

    // 3. Open DevDrawer::LocalPorts inside `apple_sheet`.
    let local_ports_sheet = press(&mut core, find_accessible_view(&apple_dev, "管理本机开放端口"));
    assert_eq!(PROBE.lock().unwrap().dev_drawer, Some(DevDrawer::LocalPorts));
    assert!(
        has_text(&local_ports_sheet, "本机开放端口"),
        "Apple sheet must render DevDrawer::LocalPorts header"
    );
    let after_local_ports = press(&mut core, find_accessible_view(&local_ports_sheet, "关闭"));
    assert_eq!(PROBE.lock().unwrap().dev_drawer, None);

    // 4. Open DevDrawer::Peer inside `apple_sheet`.
    // L2 peer card reads `ui.dev_drawer` (`drawer_on`), so its `详情` button remounts when
    // the previous drawer closes; read the freshly mounted node from `after_local_ports`.
    let peer_sheet = press(&mut core, find_accessible_view(&after_local_ports, "DevMac 详情"));
    assert_eq!(
        PROBE.lock().unwrap().dev_drawer,
        Some(DevDrawer::Peer(PEER_ONE_ID.into()))
    );
    assert!(
        has_text(&peer_sheet, "DevMac"),
        "Apple sheet must render DevDrawer::Peer title"
    );
    assert!(
        has_text(&peer_sheet, "连接体检"),
        "Apple sheet DevDrawer::Peer must render peer diagnostics action"
    );
    let _ = press(&mut core, find_accessible_view(&peer_sheet, "关闭"));
    assert_eq!(PROBE.lock().unwrap().dev_drawer, None);

    // 5. Verify cross-platform interaction & copy parity against Win11 Fluent 2 Dev v18.
    let mut win_core = Core::new(ApproxTextEngine, Size::new(Points(MAC_W), Points(MAC_H)));
    win_core.set_content_culling(false);
    win_core.mount_root(&element::Root::of::<Win11DevParityReference>());
    let win_dev = win_core.commit().expect("Win11 Dev v18 parity render").items;
    for expected in shared_layer_titles {
        assert!(
            has_text(&win_dev, expected),
            "Win11 Dev v18 parity baseline missing `{expected}`"
        );
    }
}

#[test]
fn apple_settings_sheet_v4_palette_three_ordered_tables_probe_gate_and_zero_official_mislabel() {
    // 1. Verify `ThemeConfig::resolve_palette` across AppleDesktop light/dark/accents/dynamic.
    let light_blue = ThemeConfig {
        appearance: AppearanceMode::Light,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: false,
    };
    let dark_indigo = ThemeConfig {
        appearance: AppearanceMode::Dark,
        accent: AccentPreset::Indigo,
        use_dynamic_system_accent: false,
    };
    let (d_light, p_light) = light_blue.resolve_palette(PlatformSkin::AppleDesktop, false, None);
    let (d_dark, p_dark) = dark_indigo.resolve_palette(PlatformSkin::AppleDesktop, true, None);
    assert!(!d_light);
    assert!(d_dark);
    assert_ne!(p_light.bg_canvas, p_dark.bg_canvas);
    assert_ne!(p_light.accent, p_dark.accent);

    let dyn_cfg = ThemeConfig {
        appearance: AppearanceMode::Dark,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: true,
    };
    let (_, dyn_teal) =
        dyn_cfg.resolve_palette(PlatformSkin::AppleDesktop, true, Some(0x008b94));
    let (_, dyn_coral) =
        dyn_cfg.resolve_palette(PlatformSkin::AppleDesktop, true, Some(0xd9383a));
    assert_ne!(dyn_teal.accent, dyn_coral.accent);

    // 2. Mount AppleDesktop `settings_sheet_v4` Relay page at 1200×760.
    static PROBE: Mutex<AppleProbeState> = Mutex::new(AppleProbeState {
        overlay: None,
        diag_focus_peer: None,
        net_policy_dirty: false,
        dev_drawer: None,
        toast_message: None,
    });
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<node::Submission>>> = Mutex::new(None);

    #[component]
    fn AppleSettingsRelaySheet() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().expect("actions lock") = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, apple_base_snapshot(true));
        ui.skin_override.set(Some(PlatformSkin::AppleDesktop));
        ui.overlay
            .set(Some(Overlay::Settings(SettingsSheetPage::Relay)));
        attach_apple_probe(ui, &PROBE);
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(apple_driver_button("__probe_denied", move || {
                let mut caps = BTreeSet::new();
                caps.insert(CustomNodeCapability::DataRelay);
                ui.state.update(|s| {
                    s.custom_node_probe = CustomNodeProbeUiState::Ready(CustomNodeProbeResult {
                        canonical_url: "https://probe.custom.example".into(),
                        token_supplied: false,
                        detected_capabilities: caps,
                        relay_auth: Some(RelayAuthProbeOutcome::AuthDenied),
                        rtt_ms: Some(30),
                        observed_addr: None,
                        detail: None,
                    });
                });
            }))
            .child(apple_driver_button("__probe_ready", move || {
                let mut caps = BTreeSet::new();
                caps.insert(CustomNodeCapability::DataRelay);
                ui.state.update(|s| {
                    s.custom_node_probe = CustomNodeProbeUiState::Ready(CustomNodeProbeResult {
                        canonical_url: "https://probe.custom.example".into(),
                        token_supplied: false,
                        detected_capabilities: caps,
                        relay_auth: Some(RelayAuthProbeOutcome::Authenticated),
                        rtt_ms: Some(16),
                        observed_addr: None,
                        detail: None,
                    });
                });
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(MAC_W), Points(MAC_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AppleSettingsRelaySheet>());
    let relay_sheet = core.commit().expect("Apple settings_sheet_v4 relay").items;

    // Verify all 3 ordered priority tables exist.
    for table_header in ["数据中继优先级", "信令与发现优先级", "地址观测优先级"] {
        assert!(
            has_text(&relay_sheet, table_header),
            "settings_sheet_v4 missing ordered priority table `{table_header}`"
        );
    }

    // Verify zero third-party `官方` mislabeling on existing custom node.
    assert!(has_text(&relay_sheet, "自建中继节点"));
    assert!(has_text(&relay_sheet, "自定义"));
    for item in &relay_sheet {
        if let MountItem::Text { text, .. } = item
            && (text.text.contains("relay.custom.example") || text.text.contains("自建中继节点"))
        {
            assert!(
                !text.text.contains("官方"),
                "third-party custom node must not be mislabeled 官方: {}",
                text.text
            );
        }
    }

    // 3. Probe gate: open inline `+ 添加服务器` form -> save disabled -> blank token probe sends `None`.
    let form = press(&mut core, find_accessible_view(&relay_sheet, "+ 添加服务器"));
    let save_init = find_accessible_view(&form, "添加服务器");
    assert!(
        is_node_disabled(&form, save_init),
        "Apple settings_sheet_v4 must disable save before capability probe succeeds"
    );

    let (url_input, _) = find_input_config(&form, "服务器地址");
    let (_, token_cfg) = find_input_config(&form, "访问密钥");
    assert!(token_cfg.secure);
    let _ = type_text(&mut core, url_input, "https://probe.custom.example");

    let _ = drain_actions(&ACTIONS);
    let _ = press_maybe(&mut core, find_accessible_view(&form, "探测节点能力"));
    let actions = drain_actions(&ACTIONS);
    assert!(
        actions.iter().any(|action| matches!(
            action,
            Action::ProbeCustomNode {
                url,
                auth_token: None,
            } if url == "https://probe.custom.example"
        )),
        "Apple settings_sheet_v4 probe must pass auth_token: None when token input is empty (dispatched {} action(s))",
        actions.len()
    );

    // Denied probe keeps save button disabled.
    let denied = press(&mut core, find_accessible_view(&relay_sheet, "__probe_denied"));
    assert!(is_node_disabled(
        &denied,
        find_accessible_view(&denied, "添加服务器")
    ));

    // Passing probe unlocks save; committing marks dirty (`有未保存更改`) & avoids `官方` mislabeling.
    let ready = press(&mut core, find_accessible_view(&relay_sheet, "__probe_ready"));
    let save_ready = find_accessible_view(&ready, "添加服务器");
    assert!(!is_node_disabled(&ready, save_ready));

    let committed = press(&mut core, save_ready);
    assert!(PROBE.lock().unwrap().net_policy_dirty);
    assert!(has_text(&committed, "有未保存更改"));
    for item in &committed {
        if let MountItem::Text { text, .. } = item
            && text.text.contains("probe.custom.example")
        {
            assert!(
                !text.text.contains("官方"),
                "newly added third-party node must not be mislabeled 官方: {}",
                text.text
            );
        }
    }
}

#[cfg(feature = "host-runtime")]
#[test]
fn apple_ios_viewport_daily_relay_badge_opens_diag_and_copies_redacted_summary() {
    static PROBE: Mutex<AppleProbeState> = Mutex::new(AppleProbeState {
        overlay: None,
        diag_focus_peer: None,
        net_policy_dirty: false,
        dev_drawer: None,
        toast_message: None,
    });
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<node::Submission>>> = Mutex::new(None);

    #[component]
    fn AppleIosDailyWorkbench() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().expect("actions lock") = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let network = links::tests::test_network(0);
        let peer1_ep = links::tests::test_peer(1);
        let mut snap = apple_base_snapshot(false);
        snap.devices[1].display_name = Some("OfficeMac".into());
        snap.devices.push(node::Device {
            id: PEER_TWO_ID.into(),
            display_name: Some("HomeMini".into()),
            own: false,
            administrator: false,
        });
        snap.links = links::Snapshot::from_test_parts(
            Some(MemberLinks {
                network,
                peers: vec![MemberLink {
                    peer: peer1_ep,
                    display_name: Some("OfficeMac".into()),
                    session: Some(MemberLinkSession {
                        id: Some("sess-ios-slow-relay".into()),
                        paths: vec![MemberLinkPath {
                            id: "relay-slow".into(),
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
        );
        // `PlatformSkin::AppleDesktop` mounted at iOS mobile viewport (390×844).
        let ui = Ui::new(worker, snap);
        ui.skin_override.set(Some(PlatformSkin::AppleDesktop));
        attach_apple_probe(ui, &PROBE);
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(IOS_W), Points(IOS_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AppleIosDailyWorkbench>());
    let daily = core.commit().expect("Apple iOS viewport daily render").items;

    // 1. Daily device list renders cleanly without standalone `看桌面` bloat.
    assert!(has_text(&daily, "OfficeMac"));
    assert!(!has_text(&daily, "看桌面"));

    // 2. Tapping the amber relay warning badge opens single-peer Diag (`open_diag(Some(peer_id))`).
    let _ = drain_actions(&ACTIONS);
    let relay_badge = find_accessible_view_prefix(&daily, "查看连接诊断：");
    let diag = press(&mut core, relay_badge);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.overlay, Some(Overlay::Diag));
        assert_eq!(p.diag_focus_peer, Some(PEER_ONE_ID.to_owned()));
    }
    assert!(
        has_text(&diag, "连接体检与自诊断"),
        "Apple Diag sheet must render title `连接体检与自诊断`"
    );
    assert!(
        drain_actions(&ACTIONS)
            .iter()
            .any(|action| matches!(action, Action::RunNetcheck)),
        "tapping relay badge must dispatch Action::RunNetcheck"
    );

    // 3. Expanding `技术参数` and pressing `复制脱敏摘要` triggers redacted clipboard copy + toast.
    let expanded = press(&mut core, find_accessible_view(&diag, "技术参数"));
    let copy_btn = find_press_node(&expanded, "复制脱敏摘要");
    let _ = press_maybe(&mut core, copy_btn);
    assert_eq!(
        PROBE.lock().unwrap().toast_message.as_deref(),
        Some("已复制脱敏排障摘要"),
        "copying redacted diagnostic summary must emit confirmation toast"
    );
}

//! Android 16 Material 3 Expressive UI v4 behavioral & regression tests (Wave 3 Track T2).
#![cfg(test)]

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock},
};

#[cfg(feature = "host-runtime")]
use miocube_native::native_client::{
    MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks, MemberPathQuality,
};
#[cfg(feature = "host-runtime")]
use miocube_types::links::MemberPathKind;
use nsh_core::{
    ApproxTextEngine, Color, Core, EventKind, EventPayload, MountItem, Points, Size,
};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::node::{
    AclService, AclServiceSummary, Action, CustomNodeCapability, CustomNodeProbeResult,
    CustomNodeProbeUiState, CustomNodeSpec, DataRelayRule, HostFeaturesSnapshot, LocalAclSnapshot,
    NetworkAccessPolicy, NetworkPolicySnapshotDto, OFFICIAL_IROH_RELAY_URL,
    RelayAuthProbeOutcome, RemoteAclServiceSummary, RemoteAclSnapshot, Snapshot, Stage, Worker,
};
use crate::theme_v4::{AccentPreset, AppearanceMode, PlatformSkin, ThemeConfig};
#[cfg(feature = "host-runtime")]
use crate::ui_preferences::DevWebBookmark;
use crate::ui_refresh_tests::{
    find_accessible_view, find_all_press_nodes, find_input_config, find_press_node, press,
    with_local_member,
};

use super::*;

const LOCAL_ID: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const PEER_ONE_ID: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
const PEER_TWO_ID: &str = "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";

const ANDROID_W: f32 = 390.0;
const ANDROID_H: f32 = 844.0;

fn color_rgb(c: Color) -> u32 {
    (c.0 >> 8) & 0x00ff_ffff
}

fn color_alpha(c: Color) -> u8 {
    (c.0 & 0xff) as u8
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProbeState {
    route: Option<Route>,
    overlay: Option<Overlay>,
    diag_focus_peer: Option<String>,
    net_policy_dirty: bool,
    pending_leave_route: Option<Route>,
    dev_drawer: Option<DevDrawer>,
    day0_join_open: bool,
    back_available: bool,
}

impl ProbeState {
    const fn empty() -> Self {
        Self {
            route: None,
            overlay: None,
            diag_focus_peer: None,
            net_policy_dirty: false,
            pending_leave_route: None,
            dev_drawer: None,
            day0_join_open: false,
            back_available: false,
        }
    }
}

fn attach_probe(ui: Ui, slot: &'static Mutex<ProbeState>) {
    effect(move || {
        let mut s = slot.lock().expect("probe lock");
        s.route = Some(ui.route.get());
        s.overlay = ui.overlay.get();
        s.diag_focus_peer = ui.diag_focus_peer.get();
        s.net_policy_dirty = ui.net_policy_dirty.get();
        s.pending_leave_route = ui.pending_leave_route.get();
        s.dev_drawer = ui.dev_drawer.get();
        s.day0_join_open = ui.day0_join_open.get();
        s.back_available = ui.back_action().is_some();
    });
}

fn driver_button(label: &'static str, on_press: impl Fn() + 'static) -> nsh_base::ButtonElement {
    nsh_base::button()
        .accessibility_label(Some(SharedString::from(label)))
        .size(px(1.0))
        .on_press(on_press)
}

fn has_text(items: &[MountItem], expected: &str) -> bool {
    items
        .iter()
        .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected))
}

fn has_text_containing(items: &[MountItem], needle: &str) -> bool {
    items
        .iter()
        .any(|item| matches!(item, MountItem::Text { text, .. } if text.text.contains(needle)))
}

fn assert_no_ios_chevron(items: &[MountItem], context: &str) {
    let offending: Vec<&str> = items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } if text.text.contains('›') => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        offending.is_empty(),
        "Android M3 screen `{context}` must never render iOS chevron `›`, found: {offending:?}"
    );
}

fn assert_no_chevron_glyphs(items: &[MountItem], context: &str) {
    let offending: Vec<&str> = items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. }
                if text.text.contains('›') || text.text.contains('‹') =>
            {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        offending.is_empty(),
        "Android M3 screen `{context}` must never render chevron glyphs `›` or `‹`, found: {offending:?}"
    );
}

fn trigger_back(core: &mut Core<ApproxTextEngine>) -> Vec<MountItem> {
    assert!(
        core.listens(nsh_core::ROOT_ID, EventKind::BackPress),
        "expected Android back handler to be registered on ROOT_ID"
    );
    assert!(core.component_event(nsh_core::ROOT_ID, EventKind::BackPress, &EventPayload::None));
    core.commit().map(|commit| commit.items).unwrap_or_default()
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

fn android_ready_snapshot(with_custom_node: bool) -> Snapshot {
    let mut policy = NetworkAccessPolicy::default_official();
    if with_custom_node {
        let mut caps = BTreeSet::new();
        caps.insert(CustomNodeCapability::DataRelay);
        policy.custom_nodes.push(CustomNodeSpec {
            id: "node-corp-1".into(),
            url: "https://relay.corp.example".into(),
            label: Some("公司自建中继".into()),
            auth_token: None,
            capabilities: caps,
        });
        policy.data_relays.insert(
            0,
            DataRelayRule::ExternalRelay {
                url: "https://relay.corp.example".into(),
                enabled: true,
            },
        );
    }

    with_local_member(Snapshot {
        stage: Stage::Ready,
        display_name: Some("Pixel 9 Pro".into()),
        devices: vec![
            node::Device {
                id: LOCAL_ID.into(),
                display_name: Some("Pixel 9 Pro".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: PEER_ONE_ID.into(),
                display_name: Some("Workstation".into()),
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
                    AclService::DesktopStream,
                    AclService::DesktopInput,
                    AclService::Clipboard,
                    AclService::Notifications,
                    AclService::Files,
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

#[test]
fn android_m3_palette_avoids_pure_black_and_honors_dynamic_accent() {
    // 1. Dark M3 palette (backed by `m3_dark_base`) must never use pure black `#000000`
    //    and must keep elevated surface, primary container, and switch border valid & opaque.
    let dark_cfg = ThemeConfig {
        appearance: AppearanceMode::Dark,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: false,
    };
    let (is_dark, dark_p) = dark_cfg.resolve_palette(PlatformSkin::Material3Android, true, None);
    assert!(is_dark);
    assert_ne!(
        color_rgb(dark_p.bg_canvas),
        0x000000,
        "M3 dark canvas must not be pure black #000000"
    );
    assert_ne!(
        color_rgb(dark_p.bg_card),
        0x000000,
        "M3 dark card must not be pure black #000000"
    );
    assert_ne!(
        color_rgb(dark_p.bg_elevated),
        0x000000,
        "M3 dark elevated surface must not be pure black #000000"
    );
    assert_eq!(
        color_alpha(dark_p.bg_elevated),
        255,
        "M3 dark bg_elevated alpha must be opaque 255"
    );
    assert_eq!(color_alpha(dark_p.bg_card), 255);
    assert_eq!(color_alpha(dark_p.bg_canvas), 255);
    assert_eq!(color_alpha(dark_p.primary_container), 255);
    assert_eq!(color_alpha(dark_p.on_primary_container), 255);
    assert_ne!(dark_p.primary_container, dark_p.on_primary_container);
    assert_eq!(color_alpha(dark_p.switch_off_border), 255);
    assert_ne!(dark_p.switch_off_border, dark_p.bg_canvas);
    assert_ne!(dark_p.switch_off_border, dark_p.bg_card);

    // 2. Light M3 palette keeps opaque elevated surface & distinct container/switch tokens.
    let light_cfg = ThemeConfig {
        appearance: AppearanceMode::Light,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: false,
    };
    let (is_light_dark, light_p) =
        light_cfg.resolve_palette(PlatformSkin::Material3Android, false, None);
    assert!(!is_light_dark);
    assert_eq!(color_alpha(light_p.bg_elevated), 255);
    assert_eq!(color_alpha(light_p.primary_container), 255);
    assert_eq!(color_alpha(light_p.on_primary_container), 255);
    assert_ne!(light_p.primary_container, light_p.on_primary_container);
    assert_eq!(color_alpha(light_p.switch_off_border), 255);

    // 3. Dynamic system accent (Material You wallpaper seed) overrides preset when enabled,
    //    and is ignored when `use_dynamic_system_accent` is false.
    let dynamic_cfg = ThemeConfig {
        appearance: AppearanceMode::Dark,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: true,
    };
    let (_, green_dyn) =
        dynamic_cfg.resolve_palette(PlatformSkin::Material3Android, true, Some(0x1e8e3e));
    let (_, red_dyn) =
        dynamic_cfg.resolve_palette(PlatformSkin::Material3Android, true, Some(0xd93025));
    assert_ne!(
        green_dyn.accent, red_dyn.accent,
        "dynamic system accent must alter resolved accent color"
    );
    assert_ne!(
        green_dyn.primary_container, red_dyn.primary_container,
        "dynamic system accent must alter resolved primary_container"
    );

    let (_, static_a) =
        dark_cfg.resolve_palette(PlatformSkin::Material3Android, true, Some(0x1e8e3e));
    let (_, static_b) =
        dark_cfg.resolve_palette(PlatformSkin::Material3Android, true, Some(0xd93025));
    assert_eq!(
        static_a.accent, static_b.accent,
        "static preset must ignore system_accent_rgb when dynamic accent is disabled"
    );
}

#[test]
fn android_day0_stages_mount_edge_to_edge_shell_without_bottom_navigation() {
    static PROBE: Mutex<ProbeState> = Mutex::new(ProbeState::empty());

    // `Stage::New` (Welcome) and `Stage::Starting` (Start) both satisfy `needs_onboarding`
    // and must route through `shell_android_v4::render_day0_shell` without bottom NavigationBar.
    for (stage_name, stage) in [("New (Welcome)", Stage::New), ("Starting (Start)", Stage::Starting)]
    {
        thread_local! {
            static CURRENT_STAGE: Cell<Stage> = const { Cell::new(Stage::New) };
        }
        CURRENT_STAGE.with(|cell| cell.set(stage.clone()));

        static WORKER: OnceLock<Worker> = OnceLock::new();

        #[component]
        fn AndroidDay0Host() -> impl IntoElement {
            let worker = WORKER.get_or_init(|| Worker {
                sender: tokio::sync::mpsc::unbounded_channel().0,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            });
            let stage = CURRENT_STAGE.with(Cell::take);
            let ui = Ui::new(
                worker,
                Snapshot {
                    stage,
                    ..Default::default()
                },
            );
            ui.skin_override.set(Some(PlatformSkin::Material3Android));
            ui.mount_back_navigation(11, |_, _| {});
            attach_probe(ui, &PROBE);
            ui.screen_region()
        }

        let mut core = Core::new(ApproxTextEngine, Size::new(Points(ANDROID_W), Points(ANDROID_H)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<AndroidDay0Host>());
        let items = core.commit().expect("android day-0 render").items;

        assert!(
            has_text(&items, "MioCube"),
            "Android Day-0 stage `{stage_name}` must render MioCube brand header via render_day0_shell"
        );
        for forbidden_nav in ["设备", "本机", "设置", "添加设备"] {
            assert!(
                find_all_press_nodes(&items, forbidden_nav).is_empty(),
                "Android Day-0 stage `{stage_name}` must NOT render bottom NavigationBar/FAB `{forbidden_nav}`"
            );
        }
        assert_no_chevron_glyphs(&items, stage_name);

        if stage == Stage::New {
            {
                let p = PROBE.lock().unwrap();
                assert!(!p.day0_join_open);
                assert!(
                    !p.back_available,
                    "Day-0 Welcome root should not intercept system back"
                );
            }

            let join_items = press(&mut core, find_accessible_view(&items, "加入已有网络"));
            assert!(
                has_text(&join_items, "让已有管理员设备扫描此配对二维码"),
                "clicking 加入已有网络 must open the Day-0 Join screen"
            );
            assert_no_chevron_glyphs(&join_items, "Day0/Join");
            {
                let p = PROBE.lock().unwrap();
                assert!(
                    p.day0_join_open,
                    "opening Day-0 Join screen must set ui.day0_join_open == true"
                );
                assert!(
                    p.back_available,
                    "Ui::back_action must return Some(...) while ui.day0_join_open is true"
                );
            }

            let _ = trigger_back(&mut core);
            {
                let p = PROBE.lock().unwrap();
                assert!(
                    !p.day0_join_open,
                    "Android Back while day0_join_open is true must close Day-0 Join screen"
                );
                assert!(
                    !p.back_available,
                    "closing Day-0 Join screen must restore Welcome back availability to false"
                );
            }
        }
    }
}

#[test]
fn android_daily_localhost_accordions_and_zero_chevron_invariant() {
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn AndroidDailyLocalHost() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, android_ready_snapshot(false));
        ui.skin_override.set(Some(PlatformSkin::Material3Android));
        ui.dev_lens_enabled.set(true);
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(ANDROID_W), Points(ANDROID_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AndroidDailyLocalHost>());

    // 1. Daily screen: zero `›` and no standalone desktop `看桌面` bloat.
    let daily = core.commit().expect("android daily render").items;
    assert_no_ios_chevron(&daily, "Daily");
    assert!(!has_text(&daily, "看桌面"));

    // 2. LocalHost tab: 4 mobile-only services (no desktop KVM `共享键鼠`), zero `›`,
    //    and all 4 accordions expand to reveal their sub-preferences.
    let local_host = press(&mut core, find_press_node(&daily, "本机"));
    assert_no_ios_chevron(&local_host, "LocalHost");
    assert!(
        !has_text(&local_host, "共享键鼠"),
        "Android LocalHost must exclude desktop-only KVM (共享键鼠)"
    );
    for expected in ["远程桌面", "通用剪贴板", "跨设备通知", "接收文件"] {
        assert!(
            has_text(&local_host, expected),
            "Android LocalHost missing expected capability card `{expected}`"
        );
    }

    let stream_expanded = press(
        &mut core,
        find_accessible_view(&local_host, "展开或收起远程桌面"),
    );
    assert!(
        has_text_containing(&stream_expanded, "允许同网已授权成员连接并查看本机画面"),
        "DesktopStream accordion should reveal streaming sub-description"
    );
    assert_no_ios_chevron(&stream_expanded, "LocalHost/DesktopStream");

    let clip_expanded = press(
        &mut core,
        find_accessible_view(&local_host, "展开或收起通用剪贴板"),
    );
    assert!(
        has_text(&clip_expanded, "同步剪贴板图片"),
        "Clipboard accordion should reveal image sync sub-preference"
    );
    assert_no_ios_chevron(&clip_expanded, "LocalHost/Clipboard");

    let notif_expanded = press(
        &mut core,
        find_accessible_view(&local_host, "展开或收起跨设备通知"),
    );
    assert!(
        has_text(&notif_expanded, "收到提醒时播放提示音"),
        "Notifications accordion should reveal notification sound sub-preference"
    );
    assert!(
        has_text(&notif_expanded, "隐私预览"),
        "Notifications accordion should reveal privacy preview sub-preference"
    );
    assert_no_ios_chevron(&notif_expanded, "LocalHost/Notifications");

    let files_expanded = press(
        &mut core,
        find_accessible_view(&local_host, "展开或收起接收文件"),
    );
    assert!(
        has_text_containing(&files_expanded, "保存位置"),
        "Files accordion should reveal save directory sub-preference"
    );
    assert_no_ios_chevron(&files_expanded, "LocalHost/Files");

    // 3. Settings & Dev tabs also preserve zero `›` invariant.
    let settings = press(&mut core, find_press_node(&daily, "设置"));
    assert_no_ios_chevron(&settings, "Settings/Root");

    let dev = press(&mut core, find_press_node(&daily, "开发"));
    assert_no_ios_chevron(&dev, "Dev");
}

#[cfg(feature = "host-runtime")]
#[test]
fn android_relay_warning_badge_opens_peer_diag_not_settings() {
    static PROBE: Mutex<ProbeState> = Mutex::new(ProbeState::empty());
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<node::Submission>>> = Mutex::new(None);

    let network = links::tests::test_network(0);
    let peer_ep = links::tests::test_peer(1);
    let peer_id = peer_ep.to_string();

    #[component]
    fn AndroidRelayDaily() -> impl IntoElement {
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
        let peer_ep = links::tests::test_peer(1);
        let mut snap = android_ready_snapshot(false);
        snap.links = links::Snapshot::from_test_parts(
            Some(MemberLinks {
                network,
                peers: vec![MemberLink {
                    peer: peer_ep,
                    display_name: Some("Workstation".into()),
                    session: Some(MemberLinkSession {
                        id: Some("sess-relay-android".into()),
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
                }],
                member_data_relay_enabled: true,
                member_data_relay_available: true,
            }),
            None,
        );
        let ui = Ui::new(worker, snap);
        ui.skin_override.set(Some(PlatformSkin::Material3Android));
        attach_probe(ui, &PROBE);
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__close_overlay", move || ui.close_overlay()))
    }

    let _ = network;
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(ANDROID_W), Points(ANDROID_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AndroidRelayDaily>());
    let home = core.commit().expect("android relay daily").items;
    assert_no_ios_chevron(&home, "Daily/SlowRelay");

    // 1. Pressing the peer card's amber relay warning badge opens single-peer Diag (NOT Settings).
    let badge_btn = find_accessible_view_prefix(&home, "查看连接诊断：");
    let diag = press(&mut core, badge_btn);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.overlay, Some(Overlay::Diag));
        assert_eq!(p.route, Some(Route::Devices));
        assert_eq!(p.diag_focus_peer, Some(peer_id.clone()));
    }
    assert_no_ios_chevron(&diag, "Diag/Peer");
    assert!(
        drain_actions(&ACTIONS)
            .iter()
            .any(|action| matches!(action, Action::RunNetcheck)),
        "opening peer diag must trigger Action::RunNetcheck"
    );

    // 2. Closing diag and pressing the top home relay status strip also targets `open_diag(Some(peer_id))`.
    let _ = press(&mut core, find_accessible_view(&home, "__close_overlay"));
    let strip_btn = find_accessible_view(&home, "查看此设备连接诊断与中继状态");
    let diag2 = press(&mut core, strip_btn);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.overlay, Some(Overlay::Diag));
        assert_eq!(p.route, Some(Route::Devices));
        assert_eq!(p.diag_focus_peer, Some(peer_id));
    }
    assert_no_ios_chevron(&diag2, "Diag/HomeRelayStrip");
}

#[test]
fn android_settings_excludes_desktop_terminals_and_enforces_probe_gate_dirty_commit_leave_guard_and_zero_official_mislabel()
{
    static PROBE: Mutex<ProbeState> = Mutex::new(ProbeState::empty());
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<node::Submission>>> = Mutex::new(None);

    #[component]
    fn AndroidSettingsHost() -> impl IntoElement {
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
        let ui = Ui::new(worker, android_ready_snapshot(true));
        ui.skin_override.set(Some(PlatformSkin::Material3Android));
        attach_probe(ui, &PROBE);
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__probe_denied", move || {
                let mut caps = BTreeSet::new();
                caps.insert(CustomNodeCapability::DataRelay);
                ui.state.update(|s| {
                    s.custom_node_probe = CustomNodeProbeUiState::Ready(CustomNodeProbeResult {
                        canonical_url: "https://relay2.corp.example".into(),
                        token_supplied: false,
                        detected_capabilities: caps,
                        relay_auth: Some(RelayAuthProbeOutcome::AuthDenied),
                        rtt_ms: Some(25),
                        observed_addr: None,
                        detail: None,
                    });
                });
            }))
            .child(driver_button("__probe_ready", move || {
                let mut caps = BTreeSet::new();
                caps.insert(CustomNodeCapability::DataRelay);
                ui.state.update(|s| {
                    s.custom_node_probe = CustomNodeProbeUiState::Ready(CustomNodeProbeResult {
                        canonical_url: "https://relay2.corp.example".into(),
                        token_supplied: false,
                        detected_capabilities: caps,
                        relay_auth: Some(RelayAuthProbeOutcome::OpenNoTokenRequired),
                        rtt_ms: Some(19),
                        observed_addr: None,
                        detail: None,
                    });
                });
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(ANDROID_W), Points(ANDROID_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AndroidSettingsHost>());
    let home = core.commit().expect("android home").items;

    let desktop_terminals = ["Ghostty", "Windows Terminal", "Alacritty", "WezTerm", "iTerm2"];

    // 1. Settings Root & Advanced must never display desktop external terminal pickers or `›`.
    let root = press(&mut core, find_press_node(&home, "设置"));
    assert_no_ios_chevron(&root, "Settings/Root");
    for term in desktop_terminals {
        assert!(
            !has_text_containing(&root, term),
            "Android Settings Root must not expose desktop terminal `{term}`"
        );
    }

    let advanced = press(&mut core, find_accessible_view(&root, "进阶能力与调试"));
    assert_no_ios_chevron(&advanced, "Settings/Advanced");
    for term in desktop_terminals {
        assert!(
            !has_text_containing(&advanced, term),
            "Android Settings Advanced must not expose desktop terminal `{term}`"
        );
    }

    // 2. Relay / Access Policy page: verify zero third-party `官方` mislabeling & zero `›`.
    let relay = press(&mut core, find_accessible_view(&advanced, "接入策略"));
    assert_no_ios_chevron(&relay, "Settings/Relay");
    assert!(
        has_text(&relay, "公司自建中继"),
        "existing third-party custom node must appear on Android Relay page"
    );
    assert!(
        has_text_containing(&relay, "自定义数据中继"),
        "third-party custom node must carry custom subtitle"
    );
    for item in &relay {
        if let MountItem::Text { text, .. } = item
            && (text.text.contains("relay.corp.example") || text.text.contains("公司自建中继"))
        {
            assert!(
                !text.text.contains("官方"),
                "third-party node text must never be mislabeled 官方: {}",
                text.text
            );
        }
    }
    assert!(
        !OFFICIAL_IROH_RELAY_URL.contains("corp.example"),
        "sanity: custom URL is strictly distinct from official Iroh relay"
    );

    // 3. Open `+ 添加服务器` BottomSheet: probe gate starts disabled, blank token sends `None`.
    let sheet = press(&mut core, find_accessible_view(&relay, "+ 添加服务器"));
    assert_no_ios_chevron(&sheet, "Settings/Relay/AddCustomNodeSheet");
    let save_before_probe = find_accessible_view(&sheet, "添加服务器");
    assert!(
        is_node_disabled(&sheet, save_before_probe),
        "save custom server button must be disabled before capability probe passes"
    );

    let (url_input, _) = find_input_config(&sheet, "服务器地址");
    let (_, token_cfg) = find_input_config(&sheet, "访问密钥");
    assert!(
        token_cfg.secure,
        "custom server auth token field must be masked"
    );
    let _ = type_text(&mut core, url_input, "https://relay2.corp.example");

    // Leave auth token blank and trigger capability probe.
    let _ = drain_actions(&ACTIONS);
    let probe_btn = find_accessible_view(&sheet, "探测节点能力");
    let _ = press_maybe(&mut core, probe_btn);
    let dispatched = drain_actions(&ACTIONS);
    assert!(
        dispatched.iter().any(|action| matches!(
            action,
            Action::ProbeCustomNode {
                url,
                auth_token: None,
            } if url == "https://relay2.corp.example"
        )),
        "blank auth token must dispatch Action::ProbeCustomNode with auth_token: None (dispatched {} action(s))",
        dispatched.len()
    );

    // 4. Denied probe result MUST keep save button disabled.
    let denied_items = press(&mut core, find_accessible_view(&home, "__probe_denied"));
    let save_denied = find_accessible_view(&denied_items, "添加服务器");
    assert!(
        is_node_disabled(&denied_items, save_denied),
        "AuthDenied probe must keep save button disabled"
    );

    // 5. Passing probe result unlocks save button; committing marks `ui.net_policy_dirty == true`
    //    and renders bottom Sticky Commit Bar without mislabeling the new node as `官方`.
    let ready_items = press(&mut core, find_accessible_view(&home, "__probe_ready"));
    let save_ready = find_accessible_view(&ready_items, "添加服务器");
    assert!(
        !is_node_disabled(&ready_items, save_ready),
        "passing probe must enable save custom server button"
    );

    let after_add = press(&mut core, save_ready);
    assert!(
        PROBE.lock().unwrap().net_policy_dirty,
        "modifying network policy must set ui.net_policy_dirty == true"
    );
    assert!(
        has_text(&after_add, "有未保存的接入策略修改"),
        "dirty policy must show bottom Sticky Commit Bar banner"
    );
    assert!(has_text(&after_add, "还原"));
    assert!(has_text(&after_add, "保存策略"));
    for item in &after_add {
        if let MountItem::Text { text, .. } = item
            && text.text.contains("relay2.corp.example")
        {
            assert!(
                !text.text.contains("官方"),
                "newly added third-party node must never be mislabeled 官方: {}",
                text.text
            );
        }
    }

    // 6. Attempting to leave Relay page while dirty triggers leave confirmation sheet instead of navigating.
    let leave_prompt = press(&mut core, find_accessible_view(&relay, "返回"));
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(
            p.route,
            Some(Route::SettingsPage(SettingsSheetPage::Relay)),
            "dirty guard must block immediate navigation away from Relay page"
        );
        assert!(
            p.pending_leave_route.is_some(),
            "dirty guard must record pending_leave_route"
        );
    }
    assert!(has_text(&leave_prompt, "尚未保存接入策略"));
    assert!(has_text(&leave_prompt, "继续编辑"));
    assert!(has_text(&leave_prompt, "放弃并离开"));

    // Confirming discard navigates away and clears dirty state.
    let _ = press(&mut core, find_press_node(&leave_prompt, "放弃并离开"));
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.route, Some(Route::SettingsPage(SettingsSheetPage::Advanced)));
        assert!(!p.net_policy_dirty);
        assert!(p.pending_leave_route.is_none());
    }
}

#[cfg(feature = "host-runtime")]
#[test]
fn android_dev_four_layers_omnibar_bookmarks_readonly_peer_sheet_and_offline_collapse() {
    static PROBE: Mutex<ProbeState> = Mutex::new(ProbeState::empty());
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<node::Submission>>> = Mutex::new(None);

    #[component]
    fn AndroidDevWorkbench() -> impl IntoElement {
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
        let mut snap = android_ready_snapshot(false);
        snap.devices[1].display_name = Some("DevBox".into());
        snap.devices.push(node::Device {
            id: PEER_TWO_ID.into(),
            display_name: Some("SleepyMac".into()),
            own: false,
            administrator: false,
        });
        snap.links = links::Snapshot::from_test_parts(
            Some(MemberLinks {
                network,
                peers: vec![MemberLink {
                    peer: peer1_ep,
                    display_name: Some("DevBox".into()),
                    session: Some(MemberLinkSession {
                        id: Some("sess-dev-direct".into()),
                        paths: vec![MemberLinkPath {
                            id: "direct-0".into(),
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
        );
        let ui = Ui::new(worker, snap);
        ui.skin_override.set(Some(PlatformSkin::Material3Android));
        ui.dev_lens_enabled.set(true);
        ui.dev_web_bookmarks.set(vec![DevWebBookmark {
            id: "bm-grafana".into(),
            peer: PEER_ONE_ID.into(),
            title: "Grafana".into(),
            url: "http://127.0.0.1:3000".into(),
        }]);
        ui.route.set(Route::Dev);
        attach_probe(ui, &PROBE);
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__close_dev_drawer", move || {
                ui.dev_drawer.set(None);
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(ANDROID_W), Points(ANDROID_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AndroidDevWorkbench>());
    let dev = core.commit().expect("android dev 4-layer render").items;

    // M1: TopAppBar provides `"开发"` (and bottom nav has `"开发"`), without a duplicate 22px body header.
    assert!(has_text(&dev, "开发"));
    let dev_title_count = dev
        .iter()
        .filter(|item| matches!(item, MountItem::Text { text, .. } if text.text == "开发"))
        .count();
    assert!(
        dev_title_count <= 2,
        "Android Dev must not render a duplicate body title under TopAppBar (found {dev_title_count} occurrences of 开发)"
    );

    // M2: Quick Web (`快速内网服务`) + Bookmark with zero `★` and zero `›`
    assert!(has_text(&dev, "快速内网服务"));
    assert!(has_text(&dev, "Grafana"));
    assert_no_ios_chevron(&dev, "Dev/4Layers");
    assert!(
        !has_text_containing(&dev, "★"),
        "Android Dev bookmarks must never render star glyph `★`"
    );

    // Typing `:8080` into Omnibar and pressing Go dispatches `Action::OpenWebProxy`.
    let _ = drain_actions(&ACTIONS);
    let (omni_input, _) = find_input_config(&dev, "内网服务地址");
    let _ = type_text(&mut core, omni_input, ":8080");
    let go_btn = find_accessible_view(&dev, "前往内网服务");
    let _ = press_maybe(&mut core, go_btn);
    let actions = drain_actions(&ACTIONS);
    assert!(
        actions.iter().any(|action| matches!(
            action,
            Action::OpenWebProxy { peer, url }
                if peer == PEER_ONE_ID && url == "http://127.0.0.1:8080"
        )),
        "Android Dev omnibar Go must dispatch Action::OpenWebProxy (dispatched {} action(s))",
        actions.len()
    );

    // M3: Full-width `开发节点` card opens read-only Peer Detail BottomSheet (no desktop port table or terminal launcher).
    assert!(has_text(&dev, "开发节点"));
    assert!(has_text(&dev, "DevBox"));
    let _ = drain_actions(&ACTIONS);
    let peer_sheet = press(&mut core, find_accessible_view(&dev, "查看开发节点 DevBox 详情"));
    assert_eq!(
        PROBE.lock().unwrap().dev_drawer,
        Some(DevDrawer::Peer(PEER_ONE_ID.into()))
    );
    assert!(
        drain_actions(&ACTIONS).iter().any(|action| matches!(
            action,
            Action::ListTerminalWorkspaces { peer } if peer == PEER_ONE_ID
        )),
        "opening Android Dev peer detail sheet must request terminal workspaces"
    );
    assert!(
        has_text(&peer_sheet, "远程终端会话（只读）"),
        "Android Dev peer detail sheet must show read-only terminal sessions section"
    );
    assert!(
        has_text(&peer_sheet, "默认 SSH 命令"),
        "Android Dev peer detail sheet must show read-only SSH command block"
    );
    assert!(
        has_text_containing(&peer_sheet, "miocube ssh"),
        "Android Dev peer detail sheet must display copyable miocube ssh command"
    );
    for desktop_only in [
        "端口映射",
        "外部终端启动器",
        "Ghostty",
        "Windows Terminal",
        "Alacritty",
    ] {
        assert!(
            !has_text_containing(&peer_sheet, desktop_only),
            "Android Dev peer sheet must not render desktop-only `{desktop_only}`"
        );
    }
    assert_no_ios_chevron(&peer_sheet, "Dev/PeerSheet");

    // Close peer sheet so M4 toggle can be exercised cleanly.
    let _ = press(&mut core, find_accessible_view(&dev, "__close_dev_drawer"));

    // M4: Collapsed offline/unavailable dev peers section expands on tap.
    assert!(has_text(&dev, "离线或未开放开发服务 (1)"));
    let offline_expanded = press(
        &mut core,
        find_accessible_view(&dev, "展开或收起离线或未开放开发服务节点"),
    );
    assert!(has_text(&offline_expanded, "SleepyMac"));
    assert_no_ios_chevron(&offline_expanded, "Dev/M4Offline");
}

#[test]
fn android_device_sheet_headless_guard_visual_caps_inline_governance_and_bell_notif_sheet() {
    static PROBE: Mutex<ProbeState> = Mutex::new(ProbeState::empty());
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn AndroidDeviceSheetHost() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let mut snap = android_ready_snapshot(false);
        snap.devices[1].display_name = Some("VisualPC".into());
        snap.devices.push(node::Device {
            id: PEER_TWO_ID.into(),
            display_name: Some("HeadlessBox".into()),
            own: false,
            administrator: false,
        });
        if let Some(remote_acl) = snap
            .host_features
            .as_mut()
            .and_then(|f| f.remote_acl.as_mut())
        {
            remote_acl.services.push(RemoteAclServiceSummary {
                provider: PEER_TWO_ID.parse().expect("valid peer two node id"),
                service: AclService::DesktopStream,
                enabled: Some(false),
                supported: Some(false),
                allowed: false,
                members_default_allow: false,
                peer_rules: BTreeMap::new(),
                saved_revision: None,
            });
        }
        let ui = Ui::new(worker, snap);
        ui.skin_override.set(Some(PlatformSkin::Material3Android));
        attach_probe(ui, &PROBE);
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__open_headless", move || {
                ui.overlay.set(Some(Overlay::DeviceSheet {
                    id: PEER_TWO_ID.into(),
                    governance: false,
                }));
            }))
            .child(driver_button("__open_visual", move || {
                ui.overlay.set(Some(Overlay::DeviceSheet {
                    id: PEER_ONE_ID.into(),
                    governance: false,
                }));
            }))
            .child(driver_button("__close_overlay", move || {
                ui.close_overlay();
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(ANDROID_W), Points(ANDROID_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AndroidDeviceSheetHost>());
    let home = core.commit().expect("android device sheet home").items;

    // 1. Headless peer: outbound FPS/bitrate streaming cap controls MUST be hidden.
    let headless_sheet = press(&mut core, find_accessible_view(&home, "__open_headless"));
    assert!(has_text(&headless_sheet, "HeadlessBox"));
    assert!(has_text(&headless_sheet, "↑ 发文件"));
    for hidden_cap in ["最高帧率", "最高码率", "144", "80M"] {
        assert!(
            !has_text(&headless_sheet, hidden_cap),
            "headless peer DeviceSheet must hide streaming cap control `{hidden_cap}`"
        );
    }
    assert_no_chevron_glyphs(&headless_sheet, "DeviceSheet/Headless");
    let _ = press(&mut core, find_accessible_view(&home, "__close_overlay"));

    // 2. Visual peer: outbound FPS/bitrate streaming cap controls MUST be shown.
    let visual_sheet = press(&mut core, find_accessible_view(&home, "__open_visual"));
    assert!(has_text(&visual_sheet, "VisualPC"));
    for visible_cap in ["远程桌面", "最高帧率", "最高码率", "144", "80M"] {
        assert!(
            has_text(&visual_sheet, visible_cap),
            "visual peer DeviceSheet must show streaming cap control `{visible_cap}`"
        );
    }
    assert_no_chevron_glyphs(&visual_sheet, "DeviceSheet/Visual");

    // 3. Navigate into inline M3 Governance subpage: zero `›`/`‹` chevrons and zero desktop `apple_sheet` fallback.
    let gov_sheet = press(
        &mut core,
        find_accessible_view(&visual_sheet, "高级权限与成员治理"),
    );
    assert_eq!(
        PROBE.lock().unwrap().overlay,
        Some(Overlay::DeviceSheet {
            id: PEER_ONE_ID.into(),
            governance: false,
        }),
        "Governance must navigate inline inside Android M3 DeviceSheet without switching overlays"
    );
    assert!(has_text_containing(&gov_sheet, "管理与安全 · VisualPC"));
    assert!(has_text(&gov_sheet, "节点 ID 指纹"));
    assert!(has_text(&gov_sheet, "设为优先中继"));
    assert!(has_text(&gov_sheet, "撤销访问并移除此设备"));
    assert!(
        has_text(&gov_sheet, "←"),
        "inline M3 Governance subpage must render Android ← back arrow"
    );
    assert!(
        !has_text(&gov_sheet, "完成"),
        "Android Governance subpage must not fall back to desktop apple_sheet chrome"
    );
    assert_no_chevron_glyphs(&gov_sheet, "DeviceSheet/Governance");

    // Returning via inline Android `←` restores DeviceSheet Root.
    let back_to_root = press(&mut core, find_accessible_view(&gov_sheet, "返回"));
    assert!(has_text(&back_to_root, "最高帧率"));
    assert_no_chevron_glyphs(&back_to_root, "DeviceSheet/BackToRoot");
    let _ = press(&mut core, find_accessible_view(&home, "__close_overlay"));

    // 4. TopAppBar Bell button routes to native M3 `Overlay::NotifOpts(Root)` (not desktop `Overlay::Notifications`).
    let notif_sheet = press(&mut core, find_accessible_view(&home, "跨设备通知"));
    assert_eq!(
        PROBE.lock().unwrap().overlay,
        Some(Overlay::NotifOpts(NotifSheetPage::Root)),
        "Android TopAppBar Bell button must open Overlay::NotifOpts(NotifSheetPage::Root)"
    );
    assert_no_chevron_glyphs(&notif_sheet, "TopAppBar/NotifOpts");
}

#[test]
fn android_back_key_priority_stack_routes_and_precedence() {
    static PROBE: Mutex<ProbeState> = Mutex::new(ProbeState::empty());
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn AndroidBackHost() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, android_ready_snapshot(false));
        ui.skin_override.set(Some(PlatformSkin::Material3Android));
        ui.dev_lens_enabled.set(true);
        ui.mesh_lens_enabled.set(true);
        ui.mount_back_navigation(42, |_, _| {});
        attach_probe(ui, &PROBE);
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(driver_button("__route_local_services", move || {
                ui.force_navigate(Route::SettingsPage(SettingsSheetPage::LocalServices));
            }))
            .child(driver_button("__route_relay", move || {
                ui.force_navigate(Route::SettingsPage(SettingsSheetPage::Relay));
            }))
            .child(driver_button("__route_relay_from_diag", move || {
                ui.force_navigate(Route::SettingsPage(SettingsSheetPage::RelayFromDiag));
            }))
            .child(driver_button("__route_local_host", move || {
                ui.force_navigate(Route::LocalHost);
            }))
            .child(driver_button("__route_dev", move || {
                ui.force_navigate(Route::Dev);
            }))
            .child(driver_button("__route_mesh", move || {
                ui.force_navigate(Route::Mesh);
            }))
            .child(driver_button("__route_settings_root", move || {
                ui.force_navigate(Route::SettingsPage(SettingsSheetPage::Root));
            }))
            .child(driver_button("__stack_overlay_and_leave", move || {
                ui.force_navigate(Route::SettingsPage(SettingsSheetPage::Relay));
                ui.overlay.set(Some(Overlay::StatusPopover));
                ui.pending_leave_route.set(Some(Route::Devices));
            }))
            .child(driver_button("__stack_drawer_and_leave", move || {
                ui.force_navigate(Route::Dev);
                ui.dev_drawer.set(Some(DevDrawer::LocalGuests));
                ui.pending_leave_route.set(Some(Route::Devices));
            }))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(ANDROID_W), Points(ANDROID_H)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<AndroidBackHost>());
    let home = core.commit().expect("android back host home").items;

    // Home root (`Route::Devices`) with nothing open lets Android exit the Activity.
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.route, Some(Route::Devices));
        assert!(!p.back_available);
    }
    assert!(!core.listens(nsh_core::ROOT_ID, EventKind::BackPress));

    // (a) `SettingsPage(LocalServices)` -> `SettingsPage(Advanced)`.
    let _ = press_maybe(&mut core, find_accessible_view(&home, "__route_local_services"));
    assert!(PROBE.lock().unwrap().back_available);
    let _ = trigger_back(&mut core);
    assert_eq!(
        PROBE.lock().unwrap().route,
        Some(Route::SettingsPage(SettingsSheetPage::Advanced))
    );

    // (b) `SettingsPage(Relay)` -> `SettingsPage(Advanced)`.
    let _ = press_maybe(&mut core, find_accessible_view(&home, "__route_relay"));
    assert!(PROBE.lock().unwrap().back_available);
    let _ = trigger_back(&mut core);
    assert_eq!(
        PROBE.lock().unwrap().route,
        Some(Route::SettingsPage(SettingsSheetPage::Advanced))
    );

    // (c) `SettingsPage(RelayFromDiag)` -> `Route::Devices` + `Overlay::Diag`.
    let _ = press_maybe(&mut core, find_accessible_view(&home, "__route_relay_from_diag"));
    assert!(PROBE.lock().unwrap().back_available);
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.route, Some(Route::Devices));
        assert_eq!(p.overlay, Some(Overlay::Diag));
        assert!(p.back_available);
    }
    // Second back closes `Overlay::Diag` and lands back on home root with back unregistered.
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.route, Some(Route::Devices));
        assert_eq!(p.overlay, None);
        assert!(!p.back_available);
    }

    // (d) Non-home root tabs (`LocalHost`, `Dev`, `Mesh`, `SettingsPage(Root)`) -> `Route::Devices`.
    for (btn, expected_tab) in [
        ("__route_local_host", Route::LocalHost),
        ("__route_dev", Route::Dev),
        ("__route_mesh", Route::Mesh),
        (
            "__route_settings_root",
            Route::SettingsPage(SettingsSheetPage::Root),
        ),
    ] {
        let _ = press_maybe(&mut core, find_accessible_view(&home, btn));
        {
            let p = PROBE.lock().unwrap();
            assert_eq!(p.route, Some(expected_tab.clone()));
            assert!(
                p.back_available,
                "non-home tab `{expected_tab:?}` must register Android back to Route::Devices"
            );
        }
        let _ = trigger_back(&mut core);
        {
            let p = PROBE.lock().unwrap();
            assert_eq!(p.route, Some(Route::Devices));
            assert!(!p.back_available);
        }
    }

    // (e1) `pending_leave_route` > `Overlay` > `SettingsPage(Relay)` -> `Advanced` -> `Root` -> `Devices`.
    let _ = press_maybe(
        &mut core,
        find_accessible_view(&home, "__stack_overlay_and_leave"),
    );
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.pending_leave_route, Some(Route::Devices));
        assert_eq!(p.overlay, Some(Overlay::StatusPopover));
        assert_eq!(p.route, Some(Route::SettingsPage(SettingsSheetPage::Relay)));
        assert!(p.back_available);
    }
    // Back #1: dismisses `pending_leave_route` only.
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.pending_leave_route, None);
        assert_eq!(p.overlay, Some(Overlay::StatusPopover));
        assert_eq!(p.route, Some(Route::SettingsPage(SettingsSheetPage::Relay)));
    }
    // Back #2: closes `Overlay` only.
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.overlay, None);
        assert_eq!(p.route, Some(Route::SettingsPage(SettingsSheetPage::Relay)));
    }
    // Back #3 -> #5: walks Settings hierarchy back to `Route::Devices`.
    let _ = trigger_back(&mut core);
    assert_eq!(
        PROBE.lock().unwrap().route,
        Some(Route::SettingsPage(SettingsSheetPage::Advanced))
    );
    let _ = trigger_back(&mut core);
    assert_eq!(
        PROBE.lock().unwrap().route,
        Some(Route::SettingsPage(SettingsSheetPage::Root))
    );
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.route, Some(Route::Devices));
        assert!(!p.back_available);
    }

    // (e2) `pending_leave_route` > `DevDrawer` > `Route::Dev` -> `Route::Devices`.
    let _ = press_maybe(
        &mut core,
        find_accessible_view(&home, "__stack_drawer_and_leave"),
    );
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.pending_leave_route, Some(Route::Devices));
        assert_eq!(p.dev_drawer, Some(DevDrawer::LocalGuests));
        assert_eq!(p.route, Some(Route::Dev));
        assert!(p.back_available);
    }
    // Back #1: dismisses `pending_leave_route` only.
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.pending_leave_route, None);
        assert_eq!(p.dev_drawer, Some(DevDrawer::LocalGuests));
        assert_eq!(p.route, Some(Route::Dev));
    }
    // Back #2: closes `DevDrawer` only.
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.dev_drawer, None);
        assert_eq!(p.route, Some(Route::Dev));
    }
    // Back #3: navigates `Route::Dev` -> `Route::Devices`.
    let _ = trigger_back(&mut core);
    {
        let p = PROBE.lock().unwrap();
        assert_eq!(p.route, Some(Route::Devices));
        assert!(!p.back_available);
    }
}

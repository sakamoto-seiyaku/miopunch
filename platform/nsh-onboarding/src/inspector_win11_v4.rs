//! Windows 11 Fluent 2 right-hand Inline SplitView device inspector.

use miocube_types::{
    NodeId, VerifyingKeyId,
    desktop_stream::PeerStreamCapsPatch,
    device::DeviceAction,
    host_ipc::{AclService, LocalApiAccessTier},
    network_policy::DataRelayRule,
};
use nsh_base::button;
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, set_clipboard_text, when},
    prelude::*,
};

use crate::{
    InspectorSubpage, Overlay, Ui,
    diag_slots::{PeerHealthTone, peer_health_badge},
    node::{Action, Snapshot},
    shell_win11_v4::{fluent_secondary_button, fluent_toggle_switch},
    theme_v4::{fluent_inspector_pane_bg, fluent_segmented_active_bg, tabular_text},
    ui_icons::{FLUENT_ICON_STROKE, UiIcon, icon_with_stroke},
    ui_kit::{UiPalette, grouped_node_id},
};

const FPS_OPTIONS: [(&str, Option<u16>); 5] = [
    ("默认", None),
    ("144", Some(144)),
    ("160", Some(160)),
    ("165", Some(165)),
    ("240", Some(240)),
];

const BITRATE_OPTIONS: [(&str, Option<u16>); 5] = [
    ("默认", None),
    ("80M", Some(80)),
    ("100M", Some(100)),
    ("150M", Some(150)),
    ("200M", Some(200)),
];

const INBOUND_SERVICES: [(AclService, &str, &str); 5] = [
    (
        AclService::DesktopInput,
        "共享键鼠",
        "允许此设备与本机跨屏共享鼠标与键盘",
    ),
    (
        AclService::DesktopStream,
        "观看本机屏幕",
        "允许此设备观看并操作本机桌面",
    ),
    (
        AclService::Clipboard,
        "通用剪贴板",
        "与这台设备双向互通复制内容",
    ),
    (
        AclService::Notifications,
        "跨设备通知",
        "允许与这台设备同步跨设备通知",
    ),
    (
        AclService::Files,
        "向本机发送文件",
        "允许接收来自这台设备的文件请求",
    ),
];

fn inbound_services_for_platform() -> &'static [(AclService, &'static str, &'static str)] {
    #[cfg(target_os = "android")]
    {
        &INBOUND_SERVICES[1..]
    }
    #[cfg(not(target_os = "android"))]
    {
        &INBOUND_SERVICES
    }
}

pub(crate) fn inbound_service_state(
    s: &Snapshot,
    peer_id: &str,
    peer_node_id: Option<NodeId>,
    service: AclService,
) -> (bool, bool, bool) {
    let _ = peer_id;
    let acl_row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|r| r.service == service));

    match service {
        AclService::DesktopInput => {
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let supported = acl_row
                .map(|r| r.supported)
                .unwrap_or_else(|| s.desktop_input.status().capable);
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let supported = acl_row.map(|r| r.supported).unwrap_or(false);

            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.desktop_input.status().enabled);
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let local_enabled = acl_row.map(|r| r.enabled).unwrap_or(false);

            let allowed = match (acl_row, peer_node_id) {
                (Some(row), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
                    row.members_default_allow,
                    &row.peer_rules,
                    &nid,
                ),
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                _ => peer_id
                    .parse()
                    .ok()
                    .is_some_and(|key| s.desktop_input.status().permitted_members.contains(&key)),
                #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                _ => false,
            };
            (supported, local_enabled, allowed)
        }
        AclService::DesktopStream => {
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.desktop_stream.host_enabled_state());
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let local_enabled = acl_row.map(|r| r.enabled).unwrap_or(false);

            let allowed = match (acl_row, peer_node_id) {
                (Some(row), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
                    row.members_default_allow,
                    &row.peer_rules,
                    &nid,
                ),
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                _ => s.desktop_stream.host_allowed(peer_id),
                #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                _ => false,
            };
            (supported, local_enabled, allowed)
        }
        AclService::Clipboard => {
            let supported = acl_row
                .map(|r| r.supported)
                .unwrap_or_else(|| s.clipboard.is_some());
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.clipboard.as_ref().is_some_and(|c| c.enabled()));
            let allowed = match (acl_row, peer_node_id) {
                (Some(row), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
                    row.members_default_allow,
                    &row.peer_rules,
                    &nid,
                ),
                _ => false,
            };
            (supported, local_enabled, allowed)
        }
        AclService::Notifications => {
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or(s.notifications.enabled);
            let allowed = match (acl_row, peer_node_id) {
                (Some(row), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
                    row.members_default_allow,
                    &row.peer_rules,
                    &nid,
                ),
                _ => false,
            };
            (supported, local_enabled, allowed)
        }
        AclService::Files => {
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.files.receiving_enabled());
            #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
            let local_enabled = acl_row.map(|r| r.enabled).unwrap_or(false);

            let allowed = match (acl_row, peer_node_id) {
                (Some(row), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
                    row.members_default_allow,
                    &row.peer_rules,
                    &nid,
                ),
                #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
                _ => s.files.allowed_peers.iter().any(|p| p == peer_id),
                #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
                _ => false,
            };
            (supported, local_enabled, allowed)
        }
        _ => (false, false, false),
    }
}

pub(crate) fn dispatch_peer_acl(
    ui: Ui,
    peer_id: &str,
    peer_node_id: Option<NodeId>,
    service: AclService,
    allowed: bool,
) {
    match service {
        AclService::DesktopInput => {
            let has_local_acl = ui.state.with_untracked(|s| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.local_acl.as_ref())
                    .is_some()
            });
            if let Some(nid) = peer_node_id {
                ui.send(Action::SetLocalServicePeerRule {
                    service: AclService::DesktopInput,
                    peer: nid,
                    allowed,
                });
            }
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            if !has_local_acl || peer_node_id.is_none() {
                ui.send(Action::DesktopInput(crate::desktop_input::Action::Permit {
                    peer: peer_id.to_owned(),
                    allowed,
                }));
            }
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let _ = has_local_acl;
        }
        AclService::DesktopStream => {
            let has_local_acl = ui.state.with_untracked(|s| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.local_acl.as_ref())
                    .is_some()
            });
            if let Some(nid) = peer_node_id {
                ui.send(Action::SetLocalServicePeerRule {
                    service: AclService::DesktopStream,
                    peer: nid,
                    allowed,
                });
            }
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            if !has_local_acl || peer_node_id.is_none() {
                ui.send(Action::DesktopStream(
                    crate::desktop_stream::Action::Access(peer_id.to_owned(), allowed),
                ));
            }
            #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
            let _ = has_local_acl;
        }
        AclService::Clipboard => {
            ui.send(Action::ClipboardAccess(peer_id.to_owned(), allowed));
        }
        AclService::Notifications => {
            if let Some(nid) = peer_node_id {
                ui.send(Action::SetLocalServicePeerRule {
                    service: AclService::Notifications,
                    peer: nid,
                    allowed,
                });
            }
        }
        AclService::Files => {
            if let Some(nid) = peer_node_id {
                ui.send(Action::SetLocalServicePeerRule {
                    service: AclService::Files,
                    peer: nid,
                    allowed,
                });
            }
        }
        _ => {}
    }
}

pub(crate) fn render_inspector(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    dynamic(move || match ui.inspector_subpage.get() {
        InspectorSubpage::Main => render_main_view(ui, peer_id.clone(), p),
        InspectorSubpage::Inbound => render_inbound_subpage(ui, peer_id.clone(), p),
        InspectorSubpage::Governance => render_governance_subpage(ui, peer_id.clone(), p),
    })
    .into_element()
}

fn format_win11_path_label(raw: &str) -> (String, bool) {
    if let Some(rest) = raw.strip_prefix("中转偏慢 · ") {
        (format!("中继 · {rest}"), true)
    } else if let Some(rest) = raw.strip_prefix("中转 ") {
        (format!("中继 · {rest}"), true)
    } else if raw == "中转连接" {
        ("中继".to_owned(), true)
    } else if raw.contains("中继") || raw.contains("中转") {
        (raw.to_owned(), true)
    } else {
        (raw.to_owned(), false)
    }
}

fn close_inspector(ui: Ui) {
    ui.inspector_subpage.set(InspectorSubpage::Main);
    ui.selected_inspector_peer.set(None);
}

fn close_icon_button(ui: Ui, p: UiPalette) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from("关闭设备检视栏")))
        .flex_shrink_0()
        .size(px(26.0))
        .rounded(px(4.0))
        .bg(Color::TRANSPARENT)
        .hover(move |s| s.bg(p.bg_hover))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .items_center()
        .justify_center()
        .on_press(move || close_inspector(ui))
        .child(icon_with_stroke(
            UiIcon::Close,
            12.0,
            p.text_2,
            FLUENT_ICON_STROKE,
        ))
        .into_element()
}

fn open_peer_stream(ui: Ui, peer: String) {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        ui.desktop_stream.select_peer(peer.clone());
        ui.send(Action::DesktopStream(
            crate::desktop_stream::Action::Open(peer),
        ));
    }
    #[cfg(all(target_os = "android", feature = "host-runtime", not(test)))]
    {
        let label = ui
            .state
            .with_untracked(|s| crate::peer_label(&s.devices, &peer));
        crate::device_services_v3::android_watch_desktop(peer, label, ui.message);
    }
    #[cfg(all(
        not(any(windows, test, not(feature = "host-runtime"))),
        not(all(target_os = "android", feature = "host-runtime", not(test)))
    ))]
    {
        let _ = peer;
        ui.show_toast("当前平台暂不支持桌面串流查看。".into());
    }
}

fn device_management_available(s: &Snapshot) -> bool {
    crate::devices_v3::network_available(s)
        && !s.guest_mode
        && (!s.runtime_mode.is_service_attached()
            || (cfg!(windows) && s.service_access_tier == Some(LocalApiAccessTier::Admin)))
}

#[derive(Clone, PartialEq, Eq)]
struct PeerMainMeta {
    name: String,
    online: bool,
    is_admin: bool,
    allowed_count: usize,
    is_headless: bool,
    can_stream: bool,
}

fn render_main_view(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    let peer_node_id = peer_id.parse::<NodeId>().ok();

    let id_meta = peer_id.clone();
    let peer_meta = computed(move || {
        ui.state.with(|s| {
            let dev = s.devices.iter().find(|d| d.id == id_meta);
            let name = crate::peer_label(&s.devices, &id_meta);
            let online = dev.is_some_and(|d| crate::devices_v3::device_connection(s, d).1);
            let is_admin = dev.is_some_and(|d| d.administrator);
            let allowed_count = inbound_services_for_platform()
                .iter()
                .filter(|(svc, _, _)| inbound_service_state(s, &id_meta, peer_node_id, *svc).2)
                .count();
            let stream_row = peer_node_id.and_then(|nid| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.remote_acl.as_ref())
                    .and_then(|acl| {
                        acl.services
                            .iter()
                            .find(|r| r.provider == nid && r.service == AclService::DesktopStream)
                    })
            });
            let is_headless = stream_row.is_some_and(|row| row.supported == Some(false));
            let can_stream = !is_headless
                && stream_row.is_none_or(|row| row.enabled != Some(false) && row.allowed);
            PeerMainMeta {
                name,
                online,
                is_admin,
                allowed_count,
                is_headless,
                can_stream,
            }
        })
    });

    let id_badge = peer_id.clone();
    let badge_memo = computed(move || peer_health_badge(ui, &id_badge));

    let id_diag = peer_id.clone();
    let path_pill = dynamic(move || {
        let badge = badge_memo.get();
        let (calm_label, is_relay) = format_win11_path_label(&badge.label);
        let is_warn = matches!(
            badge.tone,
            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
        ) || is_relay;
        let (bg, border, ink) = if is_warn {
            (p.amber_soft, p.amber_border, p.amber_ink)
        } else if badge.tone == PeerHealthTone::Offline {
            (p.bg_subtle, p.border, p.text_3)
        } else {
            (p.bg_subtle, p.border, p.text_2)
        };
        let diag_peer = id_diag.clone();
        button()
            .accessibility_label(Some(SharedString::from(format!(
                "查看连接诊断：{calm_label}"
            ))))
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .h(px(22.0))
            .px(px(7.0))
            .rounded(px(4.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .hover(move |s| s.bg(p.bg_hover))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
            .on_press(move || {
                ui.open_diag(Some(diag_peer.clone()));
            })
            .child(
                tabular_text(calm_label)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink),
            )
            .child(when(
                move || is_warn,
                move || icon_with_stroke(UiIcon::ChevronRight, 11.0, ink, FLUENT_ICON_STROKE),
            ))
            .into_element()
    });

    // 1. Clean 2-line header:
    //    Line 1: Status dot + device name + close button
    //    Line 2: Role badge + clickable path/relay health pill -> open_diag(Some(peer_id))
    let top_header = view()
        .flex_col()
        .flex_shrink_0()
        .gap(px(6.0))
        .px(px(14.0))
        .py(px(12.0))
        .border_b_1()
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            view()
                                .size(px(8.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(move || {
                                    let online = peer_meta.with(|m| m.online);
                                    if !online {
                                        p.dot_offline
                                    } else {
                                        let b = badge_memo.get();
                                        let (_, is_relay) = format_win11_path_label(&b.label);
                                        if is_relay
                                            || matches!(
                                                b.tone,
                                                PeerHealthTone::SlowRelay
                                                    | PeerHealthTone::DegradedDirect
                                            )
                                        {
                                            p.amber
                                        } else {
                                            p.green
                                        }
                                    }
                                }),
                        )
                        .child(
                            text(move || peer_meta.with(|m| m.name.clone()))
                                .text_size(px(14.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate()
                                .min_w(px(0.0))
                                .flex_shrink(1.0),
                        ),
                )
                .child(close_icon_button(ui, p)),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    view()
                        .h(px(22.0))
                        .px(px(7.0))
                        .rounded(px(4.0))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .items_center()
                        .justify_center()
                        .child(
                            text(move || {
                                if peer_meta.with(|m| m.is_admin) {
                                    "管理员"
                                } else {
                                    "普通成员"
                                }
                            })
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                        ),
                )
                .child(path_pill),
        );

    // 2. Real outbound quick actions (stream strictly hidden on headless peers!)
    let id_stream = peer_id.clone();
    let id_send = peer_id.clone();
    let id_reprobe = peer_id.clone();
    let quick_actions = dynamic(move || {
        let meta = peer_meta.get();
        let peer_stream = id_stream.clone();
        let peer_send = id_send.clone();
        let peer_reprobe = id_reprobe.clone();

        let mut row = view().flex_row().flex_wrap().items_center().gap(px(6.0));
        if !meta.is_headless {
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from("观看屏幕")))
                    .disabled(!meta.online || !meta.can_stream)
                    .flex_row()
                    .flex_1()
                    .min_w(px(92.0))
                    .h(px(30.0))
                    .px(px(10.0))
                    .gap(px(6.0))
                    .rounded(px(4.0))
                    .bg(p.accent)
                    .hover(move |s| s.bg(p.accent_hover))
                    .active(|s| s.opacity(0.85))
                    .disabled_style(|s| s.opacity(0.45))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .items_center()
                    .justify_center()
                    .on_press(move || open_peer_stream(ui, peer_stream.clone()))
                    .child(icon_with_stroke(
                        UiIcon::Monitor,
                        13.5,
                        p.on_accent,
                        FLUENT_ICON_STROKE,
                    ))
                    .child(
                        text("观看屏幕")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.on_accent),
                    ),
            );
        }

        row = row
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("发送文件")))
                    .disabled(!meta.online)
                    .flex_row()
                    .flex_1()
                    .min_w(px(86.0))
                    .h(px(30.0))
                    .px(px(10.0))
                    .gap(px(5.0))
                    .rounded(px(4.0))
                    .bg(p.bg_card)
                    .border_1()
                    .border_color(p.border_strong)
                    .hover(move |s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.85))
                    .disabled_style(|s| s.opacity(0.45))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .items_center()
                    .justify_center()
                    .on_press(move || {
                        ui.overlay.set(Some(Overlay::SendFile {
                            peer: Some(peer_send.clone()),
                        }));
                    })
                    .child(icon_with_stroke(
                        UiIcon::Upload,
                        13.0,
                        p.text_1,
                        FLUENT_ICON_STROKE,
                    ))
                    .child(
                        text("发文件")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    ),
            )
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("重新探测直连")))
                    .disabled(!meta.online)
                    .flex_row()
                    .w_full()
                    .h(px(28.0))
                    .px(px(10.0))
                    .gap(px(6.0))
                    .rounded(px(4.0))
                    .bg(p.bg_card)
                    .border_1()
                    .border_color(p.border_strong)
                    .hover(move |s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.85))
                    .disabled_style(|s| s.opacity(0.45))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .items_center()
                    .justify_center()
                    .on_press(move || {
                        ui.send(Action::ReprobeMemberDirect {
                            peer_id: peer_reprobe.clone(),
                        });
                        ui.show_toast("正在重新探测直连路径…".into());
                    })
                    .child(icon_with_stroke(
                        UiIcon::Refresh,
                        12.5,
                        p.text_2,
                        FLUENT_ICON_STROKE,
                    ))
                    .child(
                        text("重新探测直连")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    ),
            );

        row
    });

    // 3. Outbound Remote Desktop Caps (2 full-width stacked segmented rows, hidden on headless)
    let id_caps = peer_id.clone();
    let caps = computed(move || ui.peer_stream_caps(&id_caps));

    let id_fps = peer_id.clone();
    let fps_block = view()
        .flex_col()
        .gap(px(6.0))
        .px(px(12.0))
        .py(px(10.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text("最高帧率")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(
                    tabular_text(move || {
                        caps.get()
                            .custom_max_fps
                            .map(|v| format!("{v} fps"))
                            .unwrap_or_else(|| "默认".to_owned())
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_3),
                ),
        )
        .child(dynamic(move || {
            let cur = caps.get().custom_max_fps;
            let mut seg = view()
                .w_full()
                .grid()
                .grid_template_columns(SharedString::from("1fr 1fr 1fr 1fr 1fr"))
                .gap(px(2.0))
                .p(px(2.0))
                .rounded(px(4.0))
                .bg(p.bg_well)
                .border_1()
                .border_color(p.border);

            for (label, val) in FPS_OPTIONS {
                let active = cur == val;
                let peer_target = id_fps.clone();
                seg = seg.child(fluent_seg_item(label, active, p, move || {
                    ui.set_peer_stream_caps(
                        peer_target.clone(),
                        PeerStreamCapsPatch::CustomMaxFps(val),
                    );
                }));
            }
            seg
        }));

    let id_bit = peer_id.clone();
    let bitrate_block = view()
        .flex_col()
        .gap(px(6.0))
        .px(px(12.0))
        .py(px(10.0))
        .border_t_1()
        .border_t_color(crate::theme_v4::fluent_divider_color(p))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text("最高码率")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(
                    tabular_text(move || {
                        caps.get()
                            .custom_max_bitrate_mbps
                            .map(|v| format!("{v}M"))
                            .unwrap_or_else(|| "默认".to_owned())
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_3),
                ),
        )
        .child(dynamic(move || {
            let cur = caps.get().custom_max_bitrate_mbps;
            let mut seg = view()
                .w_full()
                .grid()
                .grid_template_columns(SharedString::from("1fr 1fr 1fr 1fr 1fr"))
                .gap(px(2.0))
                .p(px(2.0))
                .rounded(px(4.0))
                .bg(p.bg_well)
                .border_1()
                .border_color(p.border);

            for (label, val) in BITRATE_OPTIONS {
                let active = cur == val;
                let peer_target = id_bit.clone();
                seg = seg.child(fluent_seg_item(label, active, p, move || {
                    ui.set_peer_stream_caps(
                        peer_target.clone(),
                        PeerStreamCapsPatch::CustomMaxBitrateMbps(val),
                    );
                }));
            }
            seg
        }));

    let stream_section = view()
        .flex_col()
        .gap(px(6.0))
        .child(
            text("远程桌面")
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_col()
                .rounded(px(8.0))
                .bg(p.bg_card)
                .border_1()
                .border_color(p.border)
                .child(fps_block)
                .child(bitrate_block),
        )
        .child(
            text("仅对观看此设备生效，高于默认（120fps / 50M）时在浮窗控制条中增加对应档位。")
                .text_size(px(11.5))
                .text_color(p.text_3),
        );

    // 4. Bottom two inline secondary subpage entries (Inbound + Governance — zero Apple Sheet!)
    let entries_card = view()
        .flex_col()
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(
            button()
                .accessibility_label(Some(SharedString::from("此设备对本机的权限")))
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(11.0))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || ui.inspector_subpage.set(InspectorSubpage::Inbound))
                .child(
                    view()
                        .flex_col()
                        .items_start()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text(move || {
                                format!("允许「{}」访问本机", peer_meta.with(|m| m.name.clone()))
                            })
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1)
                            .truncate(),
                        )
                        .child(
                            text("此设备对本机的权限 · 键鼠、屏幕、剪贴板、通知与文件")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                                .truncate(),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            tabular_text(move || {
                                format!(
                                    "已允许 {}/{}",
                                    peer_meta.with(|m| m.allowed_count),
                                    inbound_services_for_platform().len()
                                )
                            })
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                        )
                        .child(icon_with_stroke(
                            UiIcon::ChevronRight,
                            13.0,
                            p.text_3,
                            FLUENT_ICON_STROKE,
                        )),
                ),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from("高级权限与成员治理")))
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(11.0))
                .border_t_1()
                .border_t_color(crate::theme_v4::fluent_divider_color(p))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || ui.inspector_subpage.set(InspectorSubpage::Governance))
                .child(
                    view()
                        .flex_col()
                        .items_start()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("高级权限与成员治理")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(
                            text("管理与安全 · 节点指纹、优先中继、角色与移除")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                                .truncate(),
                        ),
                )
                .child(icon_with_stroke(
                    UiIcon::ChevronRight,
                    13.0,
                    p.text_3,
                    FLUENT_ICON_STROKE,
                )),
        );

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(fluent_inspector_pane_bg(p))
        .child(top_header)
        .child(
            scroll().flex_1().min_h(px(0.0)).child(
                view()
                    .flex_col()
                    .gap(px(14.0))
                    .p(px(14.0))
                    .pb(px(36.0))
                    .child(quick_actions)
                    .child(when(
                        move || !peer_meta.with(|m| m.is_headless),
                        move || stream_section.clone(),
                    ))
                    .child(entries_card),
            ),
        )
        .into_element()
}

fn fluent_seg_item(
    label: &'static str,
    active: bool,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let active_bg = fluent_segmented_active_bg(p);
    button()
        .accessibility_label(Some(SharedString::from(label)))
        .selected(active)
        .flex_col()
        .items_center()
        .justify_center()
        .h(px(26.0))
        .min_w(px(0.0))
        .rounded(px(3.0))
        .bg(if active { active_bg } else { Color::TRANSPARENT })
        .border_1()
        .border_color(if active {
            p.border_strong
        } else {
            Color::TRANSPARENT
        })
        .hover(move |s| s.bg(if active { active_bg } else { p.bg_hover }))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(
            tabular_text(label)
                .text_size(px(11.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { p.text_1 } else { p.text_2 }),
        )
        .into_element()
}

fn subpage_top_bar(ui: Ui, back_label: &'static str, p: UiPalette) -> View {
    view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(px(12.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(p.border)
        .child(
            button()
                .accessibility_label(Some(SharedString::from(back_label)))
                .h(px(26.0))
                .px(px(6.0))
                .rounded(px(4.0))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .items_center()
                .justify_center()
                .on_press(move || ui.inspector_subpage.set(InspectorSubpage::Main))
                .child(
                    text(back_label)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                ),
        )
        .child(close_icon_button(ui, p))
}

// ============================================================================
// Secondary Subpage 1: `允许「{peer_name}」访问本机` (`InspectorSubpage::Inbound`)
// ============================================================================

fn render_inbound_subpage(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    let peer_node_id = peer_id.parse::<NodeId>().ok();

    let id_name = peer_id.clone();
    let peer_name = computed(move || ui.state.with(|s| crate::peer_label(&s.devices, &id_name)));

    let header = view()
        .flex_col()
        .gap(px(2.0))
        .child(
            text(move || format!("允许「{}」访问本机", peer_name.get()))
                .text_size(px(14.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1)
                .truncate(),
        )
        .child(
            text("此设备对本机的权限 · 与「本机协作」实时双向同步")
                .text_size(px(11.5))
                .text_color(p.text_3),
        );

    let mut list = view().flex_col().gap(px(4.0));
    for &(service, title, desc) in inbound_services_for_platform() {
        let id_check = peer_id.clone();
        let id_toggle = peer_id.clone();
        let svc_state = computed(move || {
            ui.state
                .with(|s| inbound_service_state(s, &id_check, peer_node_id, service))
        });

        list = list.child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .min_h(px(52.0))
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(8.0))
                .bg(p.bg_card)
                .border_1()
                .border_color(p.border)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text(title)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(
                            text(move || {
                                let (supported, local_enabled, allowed) = svc_state.get();
                                if !supported {
                                    "当前宿主不支持此能力"
                                } else if !local_enabled {
                                    "本机总开关已关"
                                } else if allowed {
                                    desc
                                } else {
                                    "已禁止此设备访问"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3)
                            .truncate(),
                        ),
                )
                .child(dynamic(move || {
                    let (supported, local_enabled, allowed) = svc_state.get();
                    let disabled = !supported
                        || !local_enabled
                        || (matches!(
                            service,
                            AclService::DesktopStream
                                | AclService::Notifications
                                | AclService::Files
                        ) && peer_node_id.is_none());
                    let peer_for_toggle = id_toggle.clone();
                    fluent_toggle_switch(
                        Some(SharedString::from(format!("允许此设备{title}"))),
                        move || allowed,
                        disabled,
                        true,
                        move |next| {
                            dispatch_peer_acl(ui, &peer_for_toggle, peer_node_id, service, next);
                        },
                        p,
                    )
                })),
        );
    }

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(fluent_inspector_pane_bg(p))
        .child(subpage_top_bar(ui, "← 返回设备选项", p))
        .child(
            scroll().flex_1().min_h(px(0.0)).child(
                view()
                    .flex_col()
                    .gap(px(12.0))
                    .p(px(14.0))
                    .pb(px(36.0))
                    .child(header)
                    .child(list),
            ),
        )
        .into_element()
}

// ============================================================================
// Secondary Subpage 2: `管理与安全` (`InspectorSubpage::Governance`)
// ============================================================================

fn render_governance_subpage(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    let peer_node_id = peer_id.parse::<NodeId>().ok();
    let peer_vk = peer_node_id.map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()));

    let confirm_role = signal(false);
    let confirm_remove = signal(false);

    let id_state = peer_id.clone();
    let gov_state = computed(move || {
        ui.state.with(|s| {
            let target = s.devices.iter().find(|d| d.id == id_state).cloned();
            let name = crate::peer_label(&s.devices, &id_state);
            let can_manage = s.administrator && device_management_available(s);
            let preferred_relay = peer_vk.is_some_and(|vk| {
                s.effective_network_policy().data_relays.iter().any(|rule| {
                    matches!(
                        rule,
                        DataRelayRule::PreferredPeer {
                            peer,
                            enabled: true
                        } if *peer == vk
                    )
                })
            });
            (target, name, can_manage, s.holds_genesis, preferred_relay)
        })
    });

    let header = view()
        .flex_col()
        .gap(px(2.0))
        .child(
            text(move || format!("管理与安全 · {}", gov_state.with(|g| g.1.clone())))
                .text_size(px(14.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1)
                .truncate(),
        )
        .child(
            text("节点身份指纹、优先中继与成员访问治理")
                .text_size(px(11.5))
                .text_color(p.text_3),
        );

    // 1. Grouped Node ID fingerprint + copy
    let id_copy = peer_id.clone();
    let grouped_id = grouped_node_id(&peer_id);
    let fingerprint_card = view()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    text("节点 ID 指纹")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(fluent_secondary_button("复制", true, true, p, move || {
                    let _ = set_clipboard_text(id_copy.clone());
                    ui.show_toast("已复制节点 ID".into());
                })),
        )
        .child(
            view()
                .p(px(8.0))
                .rounded(px(4.0))
                .bg(p.bg_well)
                .border_1()
                .border_color(p.border)
                .child(
                    tabular_text(grouped_id)
                        .font_family("Consolas, monospace")
                        .text_size(px(11.0))
                        .text_color(p.text_2),
                ),
        );

    // 2. Preferred member relay toggle (real `Action::SaveNetworkPolicy`)
    let relay_card = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(
            view()
                .flex_col()
                .gap(px(2.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    text("设为优先中继")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(
                    text(move || {
                        let (_, _, _, holds_genesis, preferred) = gov_state.get();
                        if !holds_genesis {
                            "仅创世设备可修改全网优先中继策略"
                        } else if preferred {
                            "已置顶于数据中继优先级表，直连受阻时优先经此节点转发"
                        } else {
                            "直连受阻时优先通过该正式成员协助转发数据"
                        }
                    })
                    .text_size(px(11.5))
                    .text_color(p.text_3),
                ),
        )
        .child(dynamic(move || {
            let (target, _, _, holds_genesis, preferred) = gov_state.get();
            let disabled = !holds_genesis || peer_vk.is_none() || target.is_none();
            fluent_toggle_switch(
                Some(SharedString::from("设为优先中继")),
                move || preferred,
                disabled,
                false,
                move |next| {
                    let Some(vk) = peer_vk else {
                        return;
                    };
                    let mut policy = ui.state.with_untracked(Snapshot::editable_network_policy);
                    policy.data_relays.retain(|rule| {
                        !matches!(rule, DataRelayRule::PreferredPeer { peer, .. } if *peer == vk)
                    });
                    if next {
                        policy.data_relays.insert(
                            0,
                            DataRelayRule::PreferredPeer {
                                peer: vk,
                                enabled: true,
                            },
                        );
                    }
                    ui.send(Action::SaveNetworkPolicy {
                        policy,
                        confirmation: None,
                    });
                    ui.show_toast(if next {
                        "已将该设备设为优先中继".into()
                    } else {
                        "已取消该设备的优先中继设置".into()
                    });
                },
                p,
            )
        }));

    // 3. Role promote / demote card with inline confirmation (real `Action::Manage`)
    let id_role = peer_id.clone();
    let role_card = view()
        .flex_col()
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .p(px(12.0))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("网络角色")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                let is_admin = gov_state.with(|g| {
                                    g.0.as_ref().is_some_and(|d| d.administrator)
                                });
                                if is_admin {
                                    "管理员 · 可审批新设备与管理网络"
                                } else {
                                    "普通成员 · 仅使用已授权能力"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (target, _, can_manage, _, _) = gov_state.get();
                    let is_admin = target.as_ref().is_some_and(|d| d.administrator);
                    fluent_secondary_button(
                        if is_admin {
                            "降为普通成员"
                        } else {
                            "设为管理员"
                        },
                        true,
                        can_manage && target.is_some(),
                        p,
                        move || confirm_role.update(|v| *v = !*v),
                    )
                })),
        )
        .child(when(confirm_role, move || {
            let id_exec = id_role.clone();
            dynamic(move || {
                let (target, _, can_manage, holds_genesis, _) = gov_state.get();
                let is_admin = target.as_ref().is_some_and(|d| d.administrator);
                let action = if is_admin {
                    DeviceAction::DemoteAdministrator
                } else {
                    DeviceAction::AppointAdministrator
                };
                let note = if holds_genesis {
                    "本次角色变更需要创世签名，确认后将立即签署并同步。"
                } else {
                    "本机未持有创世凭据：将先保存提案，待创世设备确认后生效。"
                };
                let id_go = id_exec.clone();
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(12.0))
                    .border_t_1()
                    .border_t_color(crate::theme_v4::fluent_divider_color(p))
                    .bg(p.bg_subtle)
                    .child(text(note).text_size(px(11.5)).text_color(p.text_2))
                    .child(
                        view()
                            .flex_row()
                            .justify_end()
                            .gap(px(6.0))
                            .child(fluent_secondary_button(
                                "取消",
                                true,
                                true,
                                p,
                                move || confirm_role.set(false),
                            ))
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("确认角色变更")))
                                    .disabled(!can_manage)
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .rounded(px(4.0))
                                    .bg(p.accent)
                                    .hover(move |s| s.bg(p.accent_hover))
                                    .disabled_style(|s| s.opacity(0.45))
                                    .items_center()
                                    .justify_center()
                                    .on_press(move || {
                                        confirm_role.set(false);
                                        ui.send(Action::Manage(id_go.clone(), action));
                                    })
                                    .child(
                                        text(if holds_genesis {
                                            "签名并执行"
                                        } else {
                                            "保存提案"
                                        })
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.on_accent),
                                    ),
                            ),
                    )
            })
        }));

    // 4. Revoke access & remove member with 2-step confirmation (real `Action::Manage`)
    let id_remove = peer_id.clone();
    let remove_section = dynamic(move || {
        let (target, name, can_manage, holds_genesis, _) = gov_state.get();
        if !confirm_remove.get() {
            return view()
                .flex_col()
                .rounded(px(8.0))
                .bg(p.bg_card)
                .border_1()
                .border_color(p.border)
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("撤销访问并移除此设备")))
                        .disabled(!can_manage || target.is_none())
                        .w_full()
                        .h(px(38.0))
                        .px(px(12.0))
                        .bg(Color::TRANSPARENT)
                        .hover(move |s| s.bg(p.red_soft))
                        .disabled_style(|s| s.opacity(0.45))
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .on_press(move || confirm_remove.set(true))
                        .child(icon_with_stroke(
                            UiIcon::Trash,
                            13.5,
                            p.red_ink,
                            FLUENT_ICON_STROKE,
                        ))
                        .child(
                            text("撤销访问并移除此设备")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.red_ink),
                        ),
                )
                .into_element();
        }

        let target_is_admin = target.as_ref().is_some_and(|d| d.administrator);
        let id_go = id_remove.clone();
        let grouped_confirm = grouped_node_id(&id_remove);
        view()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(p.red_soft)
            .border_1()
            .border_color(p.red_border)
            .child(
                text(format!("确认移除「{name}」？"))
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.red_ink),
            )
            .child(
                text(if target_is_admin && !holds_genesis {
                    "该设备为管理员：将先保存移除提案，需在创世设备上确认后吊销凭据。"
                } else {
                    "将立即吊销该设备凭据并广播移除记录，对方需重新申请或扫码才可再次加入。"
                })
                .text_size(px(11.5))
                .text_color(p.red_ink),
            )
            .child(
                tabular_text(format!("节点 ID：{grouped_confirm}"))
                    .font_family("Consolas, monospace")
                    .text_size(px(10.5))
                    .text_color(p.text_2),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("取消移除")))
                            .flex_1()
                            .h(px(28.0))
                            .rounded(px(4.0))
                            .bg(p.bg_card)
                            .border_1()
                            .border_color(p.border_strong)
                            .hover(move |s| s.bg(p.bg_hover))
                            .items_center()
                            .justify_center()
                            .on_press(move || confirm_remove.set(false))
                            .child(
                                text("取消")
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("确认撤销并移除")))
                            .disabled(!can_manage)
                            .flex_1()
                            .h(px(28.0))
                            .rounded(px(4.0))
                            .bg(p.red)
                            .hover(move |s| s.bg(p.red_hover))
                            .disabled_style(|s| s.opacity(0.45))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                confirm_remove.set(false);
                                ui.send(Action::Manage(id_go.clone(), DeviceAction::RemoveMember));
                                close_inspector(ui);
                            })
                            .child(
                                text("确认移除")
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.on_red),
                            ),
                    ),
            )
            .into_element()
    });

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(fluent_inspector_pane_bg(p))
        .child(subpage_top_bar(ui, "← 返回设备选项", p))
        .child(
            scroll().flex_1().min_h(px(0.0)).child(
                view()
                    .flex_col()
                    .gap(px(12.0))
                    .p(px(14.0))
                    .pb(px(36.0))
                    .child(header)
                    .child(fingerprint_card)
                    .child(relay_card)
                    .child(role_card)
                    .child(remove_section),
            ),
        )
        .into_element()
}

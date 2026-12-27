//! Windows 11 Fluent 2 right-hand Inline SplitView device inspector.

use miocube_types::{
    NodeId,
    desktop_stream::PeerStreamCapsPatch,
    host_ipc::AclService,
};
use nsh_base::button;
use nsh_core::{
    Color,
    element::{AnyElement, dynamic},
    prelude::*,
};

use crate::{
    Overlay, Route, SettingsSheetPage, Ui,
    diag_slots::{PeerHealthTone, peer_health_badge},
    node::{Action, Snapshot},
    shell_win11_v4::fluent_toggle_switch,
    ui_icons::{UiIcon, icon_view},
    ui_kit::UiPalette,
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
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            {
                ui.send(Action::DesktopInput(crate::desktop_input::Action::Permit {
                    peer: peer_id.to_owned(),
                    allowed,
                }));
            }
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            if let Some(nid) = peer_node_id {
                ui.send(Action::SetLocalServicePeerRule {
                    service: AclService::DesktopInput,
                    peer: nid,
                    allowed,
                });
            }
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
    dynamic(move || {
        if ui.inspector_inbound_subpage.get() {
            render_inbound_subpage(ui, peer_id.clone(), p)
        } else {
            render_main_view(ui, peer_id.clone(), p)
        }
    })
    .into_element()
}

fn inspector_pane_bg(p: UiPalette) -> Color {
    crate::theme_v4::fluent_inspector_pane_bg(p)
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
    ui.inspector_inbound_subpage.set(false);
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
        .items_center()
        .justify_center()
        .on_press(move || close_inspector(ui))
        .child(icon_view(UiIcon::Close, 12.0, p.text_2))
        .into_element()
}

fn render_main_view(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    let peer_node_id = peer_id.parse::<NodeId>().ok();

    let id_meta = peer_id.clone();
    let peer_meta = computed(move || {
        ui.state.with(|s| {
            let name = crate::peer_label(&s.devices, &id_meta);
            let online = s
                .devices
                .iter()
                .find(|d| d.id == id_meta)
                .is_some_and(|d| crate::devices_v3::device_connection(s, d).1);
            let allowed_count = INBOUND_SERVICES
                .iter()
                .filter(|(svc, _, _)| inbound_service_state(s, &id_meta, peer_node_id, *svc).2)
                .count();
            let is_headless = peer_node_id.is_some_and(|nid| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.remote_acl.as_ref())
                    .and_then(|acl| {
                        acl.services
                            .iter()
                            .find(|r| r.provider == nid && r.service == AclService::DesktopStream)
                    })
                    .is_some_and(|row| row.supported == Some(false))
            });
            (name, online, allowed_count, is_headless)
        })
    });

    let id_badge = peer_id.clone();
    let id_diag = peer_id.clone();
    let health_badge = dynamic(move || {
        let badge = peer_health_badge(ui, &id_badge);
        let (calm_label, is_relay) = format_win11_path_label(&badge.label);
        let is_warn = matches!(
            badge.tone,
            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
        ) || is_relay;
        let ink = match badge.tone {
            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect => p.amber_ink,
            PeerHealthTone::Normal if is_relay => p.amber_ink,
            PeerHealthTone::Normal => p.text_2,
            PeerHealthTone::Offline => p.text_3,
        };
        if badge.clickable_diag || is_relay {
            let diag_peer = id_diag.clone();
            let display = if is_warn {
                format!("{calm_label} ›")
            } else {
                calm_label
            };
            button()
                .accessibility_label(Some(SharedString::from(format!("查看连接路径：{display}"))))
                .flex_shrink_0()
                .h(px(22.0))
                .px(px(5.0))
                .rounded(px(4.0))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .items_center()
                .justify_center()
                .on_press(move || {
                    ui.open_diag(Some(diag_peer.clone()));
                })
                .child(
                    text(display)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ink),
                )
                .into_element()
        } else {
            text(calm_label)
                .flex_shrink_0()
                .text_size(px(11.5))
                .text_color(ink)
                .into_element()
        }
    });

    // 1. Single-line top header (strictly no `看桌面` or view-only buttons)
    let id_send = peer_id.clone();
    let top_header = view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(px(14.0))
        .py(px(12.0))
        .border_b_1()
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    view()
                        .size(px(8.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(move || {
                            if peer_meta.with(|m| m.1) {
                                p.green
                            } else {
                                p.dot_offline
                            }
                        }),
                )
                .child(
                    text(move || peer_meta.with(|m| m.0.clone()))
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1)
                        .truncate()
                        .min_w(px(0.0))
                        .flex_shrink(1.0),
                )
                .child(health_badge),
        )
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(4.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("发送文件")))
                        .flex_shrink_0()
                        .h(px(26.0))
                        .px(px(8.0))
                        .rounded(px(4.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border_strong)
                        .hover(move |s| s.bg(p.bg_hover))
                        .items_center()
                        .justify_center()
                        .on_press(move || {
                            ui.overlay.set(Some(Overlay::SendFile {
                                peer: Some(id_send.clone()),
                            }));
                        })
                        .child(
                            text("↑ 发文件")
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                )
                .child(close_icon_button(ui, p)),
        );

    // 1b. Calm link status + direct reprobe card (when online)
    let id_conn = peer_id.clone();
    let id_reprobe = peer_id.clone();
    let connection_card = dynamic(move || {
        if !peer_meta.with(|m| m.1) {
            return None;
        }
        let badge = peer_health_badge(ui, &id_conn);
        let (calm_label, is_relay) = format_win11_path_label(&badge.label);
        let is_warn = matches!(
            badge.tone,
            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
        ) || is_relay;
        let reprobe_peer = id_reprobe.clone();
        let status_peer = id_conn.clone();

        Some(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(10.0))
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
                            button()
                                .accessibility_label(Some(SharedString::from(format!(
                                    "连接路径：{calm_label}"
                                ))))
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .bg(Color::TRANSPARENT)
                                .rounded(px(4.0))
                                .on_press(move || {
                                    ui.open_diag(Some(status_peer.clone()));
                                })
                                .child(
                                    view()
                                        .size(px(6.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(if is_warn { p.amber } else { p.green }),
                                )
                                .child(
                                    text(if is_relay {
                                        format!("{calm_label} ›")
                                    } else {
                                        calm_label
                                    })
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if is_warn { p.amber_ink } else { p.text_1 })
                                    .truncate(),
                                ),
                        )
                        .child(
                            text(if is_relay {
                                "当前经中继转发 · 点击管理中继策略"
                            } else {
                                "直连路径状态正常"
                            })
                            .text_size(px(11.0))
                            .text_color(p.text_3)
                            .truncate(),
                        ),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("重新探测直连")))
                        .flex_shrink_0()
                        .h(px(26.0))
                        .px(px(9.0))
                        .rounded(px(4.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border_strong)
                        .hover(move |s| s.bg(p.bg_hover))
                        .active(|s| s.opacity(0.85))
                        .items_center()
                        .justify_center()
                        .on_press(move || {
                            ui.send(Action::ReprobeMemberDirect {
                                peer_id: reprobe_peer.clone(),
                            });
                            ui.show_toast("正在重新探测直连路径…".into());
                        })
                        .child(
                            text("重新探测直连")
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                ),
        )
    });

    // 2. Outbound Remote Desktop Caps card (strictly no dark orb preview, no reset-default button)
    let id_caps = peer_id.clone();
    let caps = computed(move || ui.peer_stream_caps(&id_caps));

    let id_fps = peer_id.clone();
    let fps_row = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(10.0))
        .child(
            text("最高帧率")
                .flex_shrink_0()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_1),
        )
        .child(dynamic(move || {
            let cur = caps.get().custom_max_fps;
            let mut seg = view()
                .flex_1()
                .min_w(px(0.0))
                .grid()
                .grid_template_columns(SharedString::from("1fr 1fr 1fr 1fr 1fr"))
                .gap(px(2.0))
                .p(px(2.0))
                .rounded(px(4.0))
                .bg(p.bg_subtle)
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
    let bitrate_row = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(10.0))
        .border_t_1()
        .border_t_color(p.border)
        .child(
            text("最高码率")
                .flex_shrink_0()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_1),
        )
        .child(dynamic(move || {
            let cur = caps.get().custom_max_bitrate_mbps;
            let mut seg = view()
                .flex_1()
                .min_w(px(0.0))
                .grid()
                .grid_template_columns(SharedString::from("1fr 1fr 1fr 1fr 1fr"))
                .gap(px(2.0))
                .p(px(2.0))
                .rounded(px(4.0))
                .bg(p.bg_subtle)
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
                .overflow_hidden()
                .child(fps_row)
                .child(bitrate_row),
        )
        .child(
            text("仅对观看此设备生效，高于默认（120fps / 50M）时在浮窗控制条中增加对应档位。")
                .text_size(px(11.5))
                .text_color(p.text_3),
        );

    // 3. Bottom two entry cards (Inbound permissions subpage + Governance overlay)
    let id_gov = peer_id.clone();
    let entries_card = view()
        .flex_col()
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            button()
                .accessibility_label(Some(SharedString::from("管理允许该设备访问本机的权限")))
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(11.0))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .on_press(move || ui.inspector_inbound_subpage.set(true))
                .child(
                    view()
                        .flex_col()
                        .items_start()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text(move || {
                                format!("允许「{}」访问本机", peer_meta.with(|m| m.0.clone()))
                            })
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1)
                            .truncate(),
                        )
                        .child(
                            text("共享键鼠、观看屏幕、剪贴板、通知与文件")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                                .truncate(),
                        ),
                )
                .child(
                    text(move || format!("已允许 {}/5 ›", peer_meta.with(|m| m.2)))
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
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
                .border_t_color(p.border)
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.overlay.set(Some(Overlay::DeviceSheet {
                        id: id_gov.clone(),
                        governance: true,
                    }));
                })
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
                            text("角色任免、代管访问授权、链路诊断与移除")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                                .truncate(),
                        ),
                )
                .child(
                    text("›")
                        .flex_shrink_0()
                        .text_size(px(14.0))
                        .text_color(p.text_3),
                ),
        );

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(inspector_pane_bg(p))
        .child(top_header)
        .child(
            scroll().flex_1().min_h(px(0.0)).child(
                view()
                    .flex_col()
                    .gap(px(14.0))
                    .p(px(14.0))
                    .pb(px(36.0))
                    .child(connection_card)
                    .child(when(
                        move || !peer_meta.with(|m| m.3),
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
    let active_bg = crate::theme_v4::fluent_segmented_active_bg(p);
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
            text(label)
                .text_size(px(11.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { p.text_1 } else { p.text_2 }),
        )
        .into_element()
}

// ============================================================================
// Secondary Subpage: `允许「{peer_name}」访问本机`
// ============================================================================

fn render_inbound_subpage(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    let peer_node_id = peer_id.parse::<NodeId>().ok();

    let id_name = peer_id.clone();
    let peer_name = computed(move || ui.state.with(|s| crate::peer_label(&s.devices, &id_name)));

    let id_summary = peer_id.clone();
    let batch_flags = computed(move || {
        ui.state.with(|s| {
            let mut can_deny_any = false;
            let mut can_allow_any = false;
            for (svc, _, _) in INBOUND_SERVICES {
                let (supported, local_enabled, allowed) =
                    inbound_service_state(s, &id_summary, peer_node_id, svc);
                if supported && local_enabled {
                    if allowed {
                        can_deny_any = true;
                    } else {
                        can_allow_any = true;
                    }
                }
            }
            (can_deny_any, can_allow_any)
        })
    });

    let top_bar = view()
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
                .accessibility_label(Some(SharedString::from("返回设备选项")))
                .h(px(26.0))
                .px(px(6.0))
                .rounded(px(4.0))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .items_center()
                .justify_center()
                .on_press(move || ui.inspector_inbound_subpage.set(false))
                .child(
                    text("← 返回设备选项")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                ),
        )
        .child(close_icon_button(ui, p));

    let id_deny_all = peer_id.clone();
    let id_allow_all = peer_id.clone();
    let quick_actions = view()
        .flex_col()
        .gap(px(8.0))
        .child(
            view()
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
                    text("与「本机协作」实时双向同步")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ),
        )
        .child(dynamic(move || {
            let (can_deny_any, can_allow_any) = batch_flags.get();
            let deny_peer = id_deny_all.clone();
            let allow_peer = id_allow_all.clone();
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("全部禁止")))
                        .disabled(!can_deny_any)
                        .flex_1()
                        .h(px(28.0))
                        .rounded(px(4.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border_strong)
                        .hover(move |s| s.bg(p.red_soft))
                        .disabled_style(|s| s.opacity(0.45))
                        .items_center()
                        .justify_center()
                        .on_press(move || {
                            let targets: Vec<AclService> = ui.state.with_untracked(|s| {
                                INBOUND_SERVICES
                                    .iter()
                                    .filter_map(|(svc, _, _)| {
                                        let (sup, en, allowed) =
                                            inbound_service_state(s, &deny_peer, peer_node_id, *svc);
                                        (sup && en && allowed).then_some(*svc)
                                    })
                                    .collect()
                            });
                            for svc in targets {
                                dispatch_peer_acl(ui, &deny_peer, peer_node_id, svc, false);
                            }
                        })
                        .child(
                            text("全部禁止")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.red_ink),
                        ),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("恢复全部允许")))
                        .disabled(!can_allow_any)
                        .flex_1()
                        .h(px(28.0))
                        .rounded(px(4.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border_strong)
                        .hover(move |s| s.bg(p.bg_hover))
                        .disabled_style(|s| s.opacity(0.45))
                        .items_center()
                        .justify_center()
                        .on_press(move || {
                            let targets: Vec<AclService> = ui.state.with_untracked(|s| {
                                INBOUND_SERVICES
                                    .iter()
                                    .filter_map(|(svc, _, _)| {
                                        let (sup, en, allowed) =
                                            inbound_service_state(s, &allow_peer, peer_node_id, *svc);
                                        (sup && en && !allowed).then_some(*svc)
                                    })
                                    .collect()
                            });
                            for svc in targets {
                                dispatch_peer_acl(ui, &allow_peer, peer_node_id, svc, true);
                            }
                        })
                        .child(
                            text("恢复全部允许")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                )
        }));

    let mut list = view().flex_col().gap(px(4.0));
    for (service, title, desc) in INBOUND_SERVICES {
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
        .bg(inspector_pane_bg(p))
        .child(top_bar)
        .child(
            scroll().flex_1().min_h(px(0.0)).child(
                view()
                    .flex_col()
                    .gap(px(12.0))
                    .p(px(14.0))
                    .pb(px(36.0))
                    .child(quick_actions)
                    .child(list),
            ),
        )
        .into_element()
}

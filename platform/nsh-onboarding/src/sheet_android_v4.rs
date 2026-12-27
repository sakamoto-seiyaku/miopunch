//! Android 16 Material 3 ModalBottomSheet device options panel:
//! - `governance == true`: delegates to `daily_sheets_v4::render_device_sheet(ui, peer_id, true, p)`
//! - `governance == false`: authentic M3 ModalBottomSheet (28px top radius, centered 32x4 drag
//!   handle, backdrop scrim tap to dismiss, pure Android navigation without iOS chrome).

use miocube_types::{
    NodeId,
    desktop_stream::PeerStreamCapsPatch,
    host_ipc::AclService,
};
use nsh_base::{button, dialog};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic},
    prelude::*,
};

use crate::{
    Overlay, Ui, daily_sheets_v4,
    diag_slots::{PeerHealthTone, peer_health_badge},
    node::{Action, Snapshot},
    shell_android_v4::{ANDROID_LOCAL_SERVICES, m3_expressive_card, m3_switch},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{Tone, UiPalette, inline_note},
};

const FPS_PRESETS: [(Option<u16>, &str); 5] = [
    (None, "默认"),
    (Some(144), "144"),
    (Some(160), "160"),
    (Some(165), "165"),
    (Some(240), "240"),
];

const BITRATE_PRESETS: [(Option<u16>, &str); 5] = [
    (None, "默认"),
    (Some(80), "80M"),
    (Some(100), "100M"),
    (Some(150), "150M"),
    (Some(200), "200M"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
struct MobileServiceAclState {
    supported: bool,
    local_enabled: bool,
    allowed: bool,
}

fn read_mobile_service_acl(
    s: &Snapshot,
    peer_id: &str,
    peer_node_id: Option<NodeId>,
    service: AclService,
) -> MobileServiceAclState {
    let acl_row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|r| r.service == service));

    match service {
        AclService::DesktopStream => {
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.desktop_stream.host_enabled_state());
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let local_enabled = acl_row.map(|r| r.enabled).unwrap_or(false);
            let allowed = peer_node_id.is_some_and(|nid| {
                acl_row.is_some_and(|r| {
                    crate::settings_sheet_v4::acl_peer_allowed(
                        r.members_default_allow,
                        &r.peer_rules,
                        &nid,
                    )
                })
            });
            MobileServiceAclState {
                supported,
                local_enabled,
                allowed,
            }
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
            MobileServiceAclState {
                supported,
                local_enabled,
                allowed,
            }
        }
        AclService::Notifications => {
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or(s.notifications.enabled);
            let allowed = peer_node_id.is_some_and(|nid| {
                acl_row.is_some_and(|r| {
                    crate::settings_sheet_v4::acl_peer_allowed(
                        r.members_default_allow,
                        &r.peer_rules,
                        &nid,
                    )
                })
            });
            MobileServiceAclState {
                supported,
                local_enabled,
                allowed,
            }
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
                _ => {
                    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
                    {
                        s.files.allowed_peers.iter().any(|p| p == peer_id)
                    }
                    #[cfg(not(any(
                        windows,
                        target_os = "android",
                        test,
                        not(feature = "host-runtime")
                    )))]
                    {
                        let _ = peer_id;
                        false
                    }
                }
            };
            MobileServiceAclState {
                supported,
                local_enabled,
                allowed,
            }
        }
        _ => MobileServiceAclState {
            supported: false,
            local_enabled: false,
            allowed: false,
        },
    }
}

fn dispatch_mobile_service_acl(
    ui: Ui,
    peer_id: &str,
    peer_node_id: Option<NodeId>,
    service: AclService,
    allowed: bool,
) {
    match service {
        AclService::DesktopStream => {
            if let Some(nid) = peer_node_id {
                ui.send(Action::SetLocalServicePeerRule {
                    service: AclService::DesktopStream,
                    peer: nid,
                    allowed,
                });
            } else {
                #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
                ui.send(Action::DesktopStream(
                    crate::desktop_stream::Action::Access(peer_id.to_owned(), allowed),
                ));
                #[cfg(not(any(
                    windows,
                    target_os = "android",
                    test,
                    not(feature = "host-runtime")
                )))]
                let _ = (peer_id, allowed);
            }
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
            } else {
                #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
                ui.send(Action::Files(crate::shares::Action::Access(
                    peer_id.to_owned(),
                    allowed,
                )));
                #[cfg(not(any(
                    windows,
                    target_os = "android",
                    test,
                    not(feature = "host-runtime")
                )))]
                let _ = (peer_id, allowed);
            }
        }
        _ => {}
    }
}

/// Renders the Android 16 Material 3 ModalBottomSheet for a single device.
pub(crate) fn render_device_bottom_sheet(
    ui: Ui,
    peer_id: String,
    governance: bool,
    p: UiPalette,
) -> AnyElement {
    if governance {
        return daily_sheets_v4::render_device_sheet(ui, peer_id, true, p);
    }

    let inbound_subpage = signal(false);
    let peer_lookup = peer_id.clone();
    let initial_name = ui.state.with_untracked(|s| {
        s.devices
            .iter()
            .find(|d| d.id == peer_lookup)
            .map(|d| {
                d.display_name
                    .clone()
                    .unwrap_or_else(|| crate::short_id(&d.id).to_owned())
            })
            .unwrap_or_else(|| "设备选项".to_owned())
    });

    let peer_for_body = peer_id.clone();
    let sheet_body = dynamic(move || {
        let pid = peer_for_body.clone();
        if inbound_subpage.get() {
            render_inbound_subpage(ui, pid, inbound_subpage, p)
        } else {
            render_root_page(ui, pid, inbound_subpage, p)
        }
    });

    dialog()
        .label(initial_name)
        .animation(ModalAnimation::None)
        .on_cancel(move || {
            if inbound_subpage.get_untracked() {
                inbound_subpage.set(false);
            } else {
                ui.close_overlay();
            }
        })
        .child(
            view()
                .size_full()
                .flex_col()
                .items_center()
                .justify_end()
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .bg(crate::theme_v4::m3_bottom_sheet_scrim_bg())
                        .focusable(false)
                        .accessible(false)
                        .on_press(move || ui.close_overlay()),
                )
                .child(
                    view()
                        .w_full()
                        .max_w(px(560.0))
                        .max_h(relative(0.88))
                        .rounded_t(px(28.0))
                        .bg(p.bg_canvas)
                        .border_t_1()
                        .border_t_color(p.border)
                        .overflow_hidden()
                        .flex_col()
                        // Centered 32x4 M3 drag handle
                        .child(
                            view()
                                .w_full()
                                .flex_shrink_0()
                                .pt(px(12.0))
                                .pb(px(8.0))
                                .items_center()
                                .child(
                                    view()
                                        .w(px(32.0))
                                        .h(px(4.0))
                                        .rounded_full()
                                        .bg(p.border_strong),
                                ),
                        )
                        .child(
                            scroll()
                                .min_h(px(0.0))
                                .flex_shrink(1.0)
                                .child(sheet_body),
                        ),
                ),
        )
        .into_element()
}

fn render_root_page(
    ui: Ui,
    peer_id: String,
    inbound_subpage: Signal<bool>,
    p: UiPalette,
) -> AnyElement {
    let peer_node_id = peer_id.parse::<NodeId>().ok();

    let pid_dev = peer_id.clone();
    let device_meta = computed(move || {
        ui.state.with(|s| {
            let dev = s.devices.iter().find(|d| d.id == pid_dev)?;
            let name = dev
                .display_name
                .clone()
                .unwrap_or_else(|| crate::short_id(&dev.id).to_owned());
            Some((name, dev.administrator))
        })
    });

    if device_meta.with_untracked(Option::is_none) {
        return view()
            .flex_col()
            .gap(px(12.0))
            .px(px(16.0))
            .pb(px(24.0))
            .child(inline_note("该设备已不在当前成员列表中。", Tone::Amber, p))
            .into_element();
    }

    let pid_health = peer_id.clone();
    let health = computed(move || peer_health_badge(ui, &pid_health));

    let pid_caps = peer_id.clone();
    let stream_caps = computed(move || ui.peer_stream_caps(&pid_caps).normalized());

    let pid_allowed = peer_id.clone();
    let allowed_count = computed(move || {
        ui.state.with(|s| {
            ANDROID_LOCAL_SERVICES
                .iter()
                .filter(|&&svc| read_mobile_service_acl(s, &pid_allowed, peer_node_id, svc).allowed)
                .count()
        })
    });

    // 1. Single-line Device Summary Header: status dot + device name + high-contrast M3 FilledButton `[↑ 发文件]`
    //    (no standalone remote-desktop primary button in Device Sheet)
    let pid_send = peer_id.clone();
    let is_offline = computed(move || health.with(|h| h.tone == PeerHealthTone::Offline));
    let summary_header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(16.0))
        .py(px(12.0))
        .rounded(px(22.0))
        .bg(p.bg_card)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    view()
                        .size(px(8.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(move || match health.with(|h| h.tone) {
                            PeerHealthTone::Normal => p.green,
                            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect => p.amber,
                            PeerHealthTone::Offline => p.dot_offline,
                        }),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text(move || {
                                device_meta.with(|m| {
                                    m.as_ref()
                                        .map(|(name, _)| name.clone())
                                        .unwrap_or_else(|| "设备".to_owned())
                                })
                            })
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_1)
                            .truncate(),
                        )
                        .child(
                            text(move || {
                                let is_admin =
                                    device_meta.with(|m| m.as_ref().is_some_and(|(_, a)| *a));
                                if is_admin { "管理员" } else { "普通成员" }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                ),
        )
        .child(dynamic(move || {
            let offline = is_offline.get();
            let send_target = pid_send.clone();
            button()
                .accessibility_label(Some(SharedString::from("发文件")))
                .disabled(offline)
                .disabled_style(|s| s.opacity(0.42))
                .flex_shrink_0()
                .h(px(36.0))
                .px(px(15.0))
                .rounded_full()
                .bg(p.accent)
                .hover(move |s| s.bg(p.accent_hover))
                .active(|s| s.opacity(0.86))
                .items_center()
                .justify_center()
                .on_press(move || {
                    ui.overlay.set(Some(Overlay::SendFile {
                        peer: Some(send_target.clone()),
                    }));
                })
                .child(
                    text("↑ 发文件")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.on_accent),
                )
        }));

    // 1b. Calm inline connection status row + `重新探测直连` wired to `Action::ReprobeMemberDirect`
    let pid_diag = peer_id.clone();
    let pid_reprobe = peer_id.clone();
    let connection_row = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(16.0))
        .py(px(11.0))
        .rounded(px(20.0))
        .bg(p.bg_subtle)
        .border_1()
        .border_color(p.border)
        .child(
            button()
                .accessibility_label(Some(SharedString::from("查看连接诊断")))
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .flex_1()
                .min_w(px(0.0))
                .bg(Color::TRANSPARENT)
                .active(|s| s.opacity(0.8))
                .on_press(move || ui.open_diag(Some(pid_diag.clone())))
                .child(
                    view()
                        .size(px(7.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(move || match health.with(|h| h.tone) {
                            PeerHealthTone::Normal => p.green,
                            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect => p.amber,
                            PeerHealthTone::Offline => p.dot_offline,
                        }),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text(move || health.with(|h| h.label.clone()))
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(
                            text("点击查看连接体检")
                                .text_size(px(11.0))
                                .text_color(p.text_3),
                        ),
                ),
        )
        .child(dynamic(move || {
            let offline = is_offline.get();
            let target = pid_reprobe.clone();
            button()
                .accessibility_label(Some(SharedString::from("重新探测直连")))
                .disabled(offline)
                .disabled_style(|s| s.opacity(0.42))
                .flex_shrink_0()
                .h(px(34.0))
                .px(px(12.0))
                .rounded_full()
                .bg(p.bg_hover)
                .hover(move |s| s.bg(p.accent_soft))
                .active(|s| s.opacity(0.84))
                .items_center()
                .justify_center()
                .on_press(move || {
                    ui.send(Action::ReprobeMemberDirect {
                        peer_id: target.clone(),
                    });
                })
                .child(
                    text("重新探测直连")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent_ink),
                )
        }));

    // 2. `远程桌面` Outbound Caps Group: 2 compact M3 morph-pill rows (`10dp` inactive -> `999dp` pill active)
    let pid_fps = peer_id.clone();
    let fps_card = m3_expressive_card(0, 2, p).child(
        view()
            .flex_col()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(13.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        text("最高帧率")
                            .text_size(px(14.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(
                        text(move || {
                            stream_caps
                                .get()
                                .custom_max_fps
                                .map(|v| format!("{v} fps"))
                                .unwrap_or_else(|| "默认".to_owned())
                        })
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                    ),
            )
            .child(dynamic(move || {
                let current = stream_caps.get().custom_max_fps;
                let mut seg = view().w_full().flex_row().gap(px(6.0));

                for (val, label) in FPS_PRESETS {
                    let selected = current == val;
                    let target_peer = pid_fps.clone();
                    seg = seg.child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "最高帧率 {label}"
                            ))))
                            .selected(selected)
                            .flex_1()
                            .min_w(px(0.0))
                            .h(px(36.0))
                            .items_center()
                            .justify_center()
                            .when(selected, |b| b.rounded_full().bg(p.accent_soft))
                            .when(!selected, |b| {
                                b.rounded(px(10.0))
                                    .bg(p.bg_hover)
                                    .hover(move |s| s.bg(p.accent_soft))
                            })
                            .active(|s| s.opacity(0.84))
                            .on_press(move || {
                                ui.set_peer_stream_caps(
                                    target_peer.clone(),
                                    PeerStreamCapsPatch::CustomMaxFps(val),
                                );
                            })
                            .child(
                                text(label)
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected { p.accent_ink } else { p.text_2 }),
                            ),
                    );
                }
                seg
            })),
    );

    let pid_bit = peer_id.clone();
    let bitrate_card = m3_expressive_card(1, 2, p).child(
        view()
            .flex_col()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(13.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        text("最高码率")
                            .text_size(px(14.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(
                        text(move || {
                            stream_caps
                                .get()
                                .custom_max_bitrate_mbps
                                .map(|v| format!("{v}M"))
                                .unwrap_or_else(|| "默认".to_owned())
                        })
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                    ),
            )
            .child(dynamic(move || {
                let current = stream_caps.get().custom_max_bitrate_mbps;
                let mut seg = view().w_full().flex_row().gap(px(6.0));

                for (val, label) in BITRATE_PRESETS {
                    let selected = current == val;
                    let target_peer = pid_bit.clone();
                    seg = seg.child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "最高码率 {label}"
                            ))))
                            .selected(selected)
                            .flex_1()
                            .min_w(px(0.0))
                            .h(px(36.0))
                            .items_center()
                            .justify_center()
                            .when(selected, |b| b.rounded_full().bg(p.accent_soft))
                            .when(!selected, |b| {
                                b.rounded(px(10.0))
                                    .bg(p.bg_hover)
                                    .hover(move |s| s.bg(p.accent_soft))
                            })
                            .active(|s| s.opacity(0.84))
                            .on_press(move || {
                                ui.set_peer_stream_caps(
                                    target_peer.clone(),
                                    PeerStreamCapsPatch::CustomMaxBitrateMbps(val),
                                );
                            })
                            .child(
                                text(label)
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected { p.accent_ink } else { p.text_2 }),
                            ),
                    );
                }
                seg
            })),
    );

    let caps_section = view()
        .flex_col()
        .gap(px(8.0))
        .child(
            text("远程桌面")
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.accent)
                .px(px(4.0)),
        )
        .child(view().flex_col().gap(px(2.0)).child(fps_card).child(bitrate_card))
        .child(
            text("仅对观看此设备生效，高于默认（120fps / 50M）时在远程桌面控制条中增加对应档位。")
                .text_size(px(11.5))
                .text_color(p.text_3)
                .px(px(4.0)),
        );

    // 3. Bottom 2dp-gap Expressive 2-Row Group
    let pid_gov = peer_id.clone();
    let bottom_group = view()
        .flex_col()
        .gap(px(2.0))
        .child(
            m3_expressive_card(0, 2, p).child(
                button()
                    .accessibility_label(Some(SharedString::from("允许此设备访问本机")))
                    .w_full()
                    .min_h(px(64.0))
                    .px(px(16.0))
                    .py(px(12.0))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .bg(Color::TRANSPARENT)
                    .hover(move |s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.84))
                    .on_press(move || inbound_subpage.set(true))
                    .child(
                        view()
                            .flex_col()
                            .items_start()
                            .gap(px(3.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text(move || {
                                    let name = device_meta.with(|m| {
                                        m.as_ref()
                                            .map(|(n, _)| n.clone())
                                            .unwrap_or_else(|| "此设备".to_owned())
                                    });
                                    format!("允许「{name}」访问本机")
                                })
                                .text_size(px(14.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1)
                                .truncate(),
                            )
                            .child(
                                text(move || {
                                    format!(
                                        "已允许 {}/{} 项本机能力",
                                        allowed_count.get(),
                                        ANDROID_LOCAL_SERVICES.len()
                                    )
                                })
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                            ),
                    ),
            ),
        )
        .child(
            m3_expressive_card(1, 2, p).child(
                button()
                    .accessibility_label(Some(SharedString::from("高级权限与成员治理")))
                    .w_full()
                    .min_h(px(64.0))
                    .px(px(16.0))
                    .py(px(12.0))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .bg(Color::TRANSPARENT)
                    .hover(move |s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.84))
                    .on_press(move || {
                        ui.overlay.set(Some(Overlay::DeviceSheet {
                            id: pid_gov.clone(),
                            governance: true,
                        }));
                    })
                    .child(
                        view()
                            .flex_col()
                            .items_start()
                            .gap(px(3.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("高级权限与成员治理")
                                    .text_size(px(14.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text(move || {
                                    let is_admin =
                                        device_meta.with(|m| m.as_ref().is_some_and(|(_, a)| *a));
                                    let role = if is_admin { "管理员" } else { "普通成员" };
                                    format!("{role} · 角色任免、代管访问授权策略、诊断与移除")
                                })
                                .text_size(px(12.0))
                                .text_color(p.text_2)
                                .truncate(),
                            ),
                    ),
            ),
        );

    view()
        .flex_col()
        .gap(px(14.0))
        .px(px(16.0))
        .pt(px(2.0))
        .pb(px(24.0))
        .child(summary_header)
        .child(connection_row)
        .child(caps_section)
        .child(bottom_group)
        .into_element()
}

fn render_inbound_subpage(
    ui: Ui,
    peer_id: String,
    inbound_subpage: Signal<bool>,
    p: UiPalette,
) -> AnyElement {
    let peer_node_id = peer_id.parse::<NodeId>().ok();

    let pid_name = peer_id.clone();
    let peer_name = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .find(|d| d.id == pid_name)
                .map(|d| {
                    d.display_name
                        .clone()
                        .unwrap_or_else(|| crate::short_id(&d.id).to_owned())
                })
                .unwrap_or_else(|| "此设备".to_owned())
        })
    });

    let pid_any = peer_id.clone();
    let any_allowed = computed(move || {
        ui.state.with(|s| {
            ANDROID_LOCAL_SERVICES.iter().any(|&svc| {
                read_mobile_service_acl(s, &pid_any, peer_node_id, svc).allowed
            })
        })
    });

    // Subpage header with pure Android `←` back button
    let header = view()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("返回")))
                .size(px(40.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.8))
                .items_center()
                .justify_center()
                .on_press(move || inbound_subpage.set(false))
                .child(
                    text("←")
                        .text_size(px(20.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                ),
        )
        .child(
            text(move || format!("允许「{}」访问本机", peer_name.get()))
                .text_size(px(17.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1)
                .truncate()
                .flex_1()
                .min_w(px(0.0)),
        );

    // One-click batch action bar (`全部禁止` / `恢复全部允许`)
    let pid_batch = peer_id.clone();
    let batch_bar = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(4.0))
        .child(
            text("仅包含移动端支持的 4 项本机能力")
                .text_size(px(12.0))
                .text_color(p.text_3)
                .flex_1()
                .min_w(px(0.0)),
        )
        .child(dynamic(move || {
            let has_any = any_allowed.get();
            let target_peer = pid_batch.clone();
            let (label, bg, ink) = if has_any {
                ("全部禁止", p.red_soft, p.red_ink)
            } else {
                ("恢复全部允许", p.accent_soft, p.accent_ink)
            };
            button()
                .accessibility_label(Some(SharedString::from(label)))
                .flex_shrink_0()
                .h(px(34.0))
                .px(px(14.0))
                .rounded_full()
                .bg(bg)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.84))
                .items_center()
                .justify_center()
                .on_press(move || {
                    let next = !has_any;
                    for svc in ANDROID_LOCAL_SERVICES {
                        let st = ui.state.with_untracked(|s| {
                            read_mobile_service_acl(s, &target_peer, peer_node_id, svc)
                        });
                        if st.supported && st.allowed != next {
                            dispatch_mobile_service_acl(ui, &target_peer, peer_node_id, svc, next);
                        }
                    }
                })
                .child(
                    text(label)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ink),
                )
        }));

    let items: [(AclService, UiIcon, &'static str, &'static str); 4] = [
        (
            AclService::DesktopStream,
            UiIcon::Monitor,
            "远程桌面",
            "允许此设备观看本机画面与音频",
        ),
        (
            AclService::Clipboard,
            UiIcon::Clipboard,
            "通用剪贴板",
            "与这台设备双向互通复制内容",
        ),
        (
            AclService::Notifications,
            UiIcon::Bell,
            "跨设备通知",
            "允许与这台设备同步跨设备通知",
        ),
        (
            AclService::Files,
            UiIcon::File,
            "接收文件",
            "允许接收来自这台设备的文件发送请求",
        ),
    ];

    let total = items.len();
    let mut rows = view().flex_col().gap(px(2.0));
    for (idx, (svc, icon, title, allow_desc)) in items.into_iter().enumerate() {
        let pid_state = peer_id.clone();
        let svc_state = computed(move || {
            ui.state
                .with(|s| read_mobile_service_acl(s, &pid_state, peer_node_id, svc))
        });
        let pid_toggle = peer_id.clone();

        rows = rows.child(
            m3_expressive_card(idx, total, p).child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .min_h(px(64.0))
                    .px(px(16.0))
                    .py(px(12.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(dynamic(move || {
                                let st = svc_state.get();
                                let active = st.supported && st.local_enabled && st.allowed;
                                view()
                                    .size(px(38.0))
                                    .flex_shrink_0()
                                    .rounded(px(12.0))
                                    .bg(if active { p.accent_soft } else { p.bg_subtle })
                                    .items_center()
                                    .justify_center()
                                    .child(icon_view(
                                        icon,
                                        18.0,
                                        if active { p.accent_ink } else { p.text_3 },
                                    ))
                            }))
                            .child(
                                view()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(
                                        text(title)
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1),
                                    )
                                    .child(
                                        text(move || {
                                            let st = svc_state.get();
                                            if !st.supported {
                                                "当前宿主不支持"
                                            } else if !st.local_enabled {
                                                "本机总开关已关"
                                            } else if st.allowed {
                                                allow_desc
                                            } else {
                                                "已禁止此设备访问"
                                            }
                                        })
                                        .text_size(px(12.0))
                                        .text_color(p.text_2)
                                        .truncate(),
                                    ),
                            ),
                    )
                    .child(dynamic(move || {
                        let st = svc_state.get();
                        let disabled = !st.supported
                            || !st.local_enabled
                            || (svc == AclService::Notifications && peer_node_id.is_none());
                        let peer_for_send = pid_toggle.clone();
                        m3_switch(
                            Some(SharedString::from(format!("允许此设备使用{title}"))),
                            move || st.allowed,
                            disabled,
                            move |next| {
                                dispatch_mobile_service_acl(
                                    ui,
                                    &peer_for_send,
                                    peer_node_id,
                                    svc,
                                    next,
                                );
                            },
                            p,
                        )
                    })),
            ),
        );
    }

    view()
        .flex_col()
        .gap(px(12.0))
        .px(px(16.0))
        .pt(px(2.0))
        .pb(px(24.0))
        .child(header)
        .child(batch_bar)
        .child(rows)
        .into_element()
}

//! Android 16 Material 3 ModalBottomSheet device options panel:
//! - Three-state in-sheet navigation (`Root` -> `Inbound` / `Governance`), zero desktop
//!   `apple_sheet` fallback, opaque `p.bg_elevated`, `pb_safe_area()`, `>= 48dp` targets,
//!   and headless peer guard hiding outbound Remote Desktop controls.

use miocube_types::{
    NodeId, VerifyingKeyId,
    desktop_stream::PeerStreamCapsPatch,
    device::DeviceAction,
    host_ipc::AclService,
    network_policy::DataRelayRule,
};
use nsh_base::{button, dialog};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, set_clipboard_text, when},
    prelude::*,
};

use crate::{
    Overlay, Ui,
    diag_slots::{PeerHealthTone, peer_health_badge},
    node::{Action, Snapshot},
    shell_android_v4::{ANDROID_LOCAL_SERVICES, m3_expressive_card, m3_switch},
    theme_v4::tabular_text,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{Tone, UiPalette, grouped_node_id, inline_note},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AndroidSheetPage {
    Root,
    Inbound,
    Governance,
}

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
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            let local_enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.desktop_stream.host_enabled_state());
            #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
            let local_enabled = acl_row.map(|r| r.enabled).unwrap_or(false);
            let allowed = match (acl_row, peer_node_id) {
                (Some(r), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
                    r.members_default_allow,
                    &r.peer_rules,
                    &nid,
                ),
                (None, Some(_)) => true,
                _ => false,
            };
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
            let allowed = match (acl_row, peer_node_id) {
                (Some(r), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
                    r.members_default_allow,
                    &r.peer_rules,
                    &nid,
                ),
                (None, Some(_)) => true,
                _ => false,
            };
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
    let page = signal(if governance {
        AndroidSheetPage::Governance
    } else {
        AndroidSheetPage::Root
    });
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

    // Auto-close the device sheet if the inspected member leaves or is removed from the network.
    let pid_watch = peer_id.clone();
    let peer_present = computed(move || {
        ui.state
            .with(|s| s.devices.iter().any(|d| d.id == pid_watch))
    });
    let had_peer = signal(peer_present.get_untracked());
    effect(move || {
        let present = peer_present.get();
        if present {
            had_peer.set(true);
        } else if had_peer.get_untracked() {
            ui.close_overlay();
        }
    });

    let peer_for_body = peer_id.clone();
    let sheet_body = dynamic(move || {
        let pid = peer_for_body.clone();
        match page.get() {
            AndroidSheetPage::Root => render_root_page(ui, pid, page, p),
            AndroidSheetPage::Inbound => render_inbound_subpage(ui, pid, page, p),
            AndroidSheetPage::Governance => render_governance_subpage(ui, pid, page, p),
        }
    });

    dialog()
        .label(initial_name)
        .animation(ModalAnimation::None)
        .on_cancel(move || {
            if page.get_untracked() != AndroidSheetPage::Root {
                page.set(AndroidSheetPage::Root);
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
                        .bg(p.bg_elevated)
                        .border_t_1()
                        .border_t_color(p.border)
                        .pb_safe_area()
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
    page: Signal<AndroidSheetPage>,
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
                .filter(|&&svc| {
                    let st = read_mobile_service_acl(s, &pid_allowed, peer_node_id, svc);
                    st.supported && st.local_enabled && st.allowed
                })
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
                .min_h(px(48.0))
                .min_w(px(48.0))
                .px(px(16.0))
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
        .py(px(6.0))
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
                .min_h(px(48.0))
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
                .min_h(px(48.0))
                .min_w(px(48.0))
                .rounded_full()
                .bg(Color::TRANSPARENT)
                .active(|s| s.opacity(0.84))
                .items_center()
                .justify_center()
                .on_press(move || {
                    ui.send(Action::ReprobeMemberDirect {
                        peer_id: target.clone(),
                    });
                })
                .child(
                    view()
                        .h(px(34.0))
                        .px(px(12.0))
                        .rounded_full()
                        .bg(p.bg_hover)
                        .items_center()
                        .justify_center()
                        .child(
                            text("重新探测直连")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent_ink),
                        ),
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
                            .h(px(48.0))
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
                            .h(px(48.0))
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

    let is_headless_now = ui.state.with_untracked(|s| {
        peer_node_id.is_some_and(|nid| {
            s.host_features
                .as_ref()
                .and_then(|f| f.remote_acl.as_ref())
                .and_then(|acl| {
                    acl.services
                        .iter()
                        .find(|r| r.provider == nid && r.service == AclService::DesktopStream)
                })
                .is_some_and(|r| r.supported == Some(false))
        })
    });

    let caps_section = (!is_headless_now).then(|| {
        view()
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
            )
    });

    // 3. Bottom 2dp-gap Expressive 2-Row Group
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
                    .on_press(move || page.set(AndroidSheetPage::Inbound))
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
                        page.set(AndroidSheetPage::Governance);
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
    page: Signal<AndroidSheetPage>,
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
                let st = read_mobile_service_acl(s, &pid_any, peer_node_id, svc);
                st.supported && st.local_enabled && st.allowed
            })
        })
    });
    let pid_ctrl = peer_id.clone();
    let any_controllable = computed(move || {
        ui.state.with(|s| {
            ANDROID_LOCAL_SERVICES.iter().any(|&svc| {
                let st = read_mobile_service_acl(s, &pid_ctrl, peer_node_id, svc);
                st.supported && st.local_enabled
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
                .size(px(48.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.8))
                .items_center()
                .justify_center()
                .on_press(move || page.set(AndroidSheetPage::Root))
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
            let controllable = any_controllable.get();
            let target_peer = pid_batch.clone();
            let (label, bg, ink) = if has_any {
                ("全部禁止", p.red_soft, p.red_ink)
            } else {
                ("恢复全部允许", p.accent_soft, p.accent_ink)
            };
            button()
                .accessibility_label(Some(SharedString::from(label)))
                .disabled(!controllable)
                .disabled_style(|s| s.opacity(0.42))
                .flex_shrink_0()
                .min_h(px(48.0))
                .px(px(16.0))
                .rounded_full()
                .bg(bg)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.84))
                .items_center()
                .justify_center()
                .on_press(move || {
                    if !any_controllable.get_untracked() {
                        return;
                    }
                    let next = !has_any;
                    for svc in ANDROID_LOCAL_SERVICES {
                        let st = ui.state.with_untracked(|s| {
                            read_mobile_service_acl(s, &target_peer, peer_node_id, svc)
                        });
                        if st.supported && st.local_enabled && st.allowed != next {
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

fn render_governance_subpage(
    ui: Ui,
    peer_id: String,
    page: Signal<AndroidSheetPage>,
    p: UiPalette,
) -> AnyElement {
    let peer_vk = peer_id.parse::<VerifyingKeyId>().ok();
    let confirm_role = signal(false);
    let confirm_remove = signal(false);

    let pid_state = peer_id.clone();
    let gov_state = computed(move || {
        ui.state.with(|s| {
            let target = s.devices.iter().find(|d| d.id == pid_state).cloned();
            let name = target
                .as_ref()
                .map(|d| {
                    d.display_name
                        .clone()
                        .unwrap_or_else(|| crate::short_id(&d.id).to_owned())
                })
                .unwrap_or_else(|| crate::short_id(&pid_state).to_owned());
            let can_manage = s.administrator && !s.network_paused;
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
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("返回")))
                .size(px(48.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.8))
                .items_center()
                .justify_center()
                .on_press(move || page.set(AndroidSheetPage::Root))
                .child(
                    text("←")
                        .text_size(px(20.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                ),
        )
        .child(
            text(move || format!("管理与安全 · {}", gov_state.with(|g| g.1.clone())))
                .text_size(px(17.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1)
                .truncate()
                .flex_1()
                .min_w(px(0.0)),
        );

    let id_copy = peer_id.clone();
    let grouped_id = grouped_node_id(&peer_id);
    let fingerprint_card = m3_expressive_card(0, 3, p).child(
        view()
            .flex_col()
            .gap(px(10.0))
            .p(px(16.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        text("节点 ID 指纹")
                            .text_size(px(14.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("复制节点 ID")))
                            .min_h(px(48.0))
                            .px(px(16.0))
                            .rounded_full()
                            .bg(p.accent_soft)
                            .hover(move |s| s.bg(p.bg_hover))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                let _ = set_clipboard_text(id_copy.clone());
                                ui.show_toast("已复制节点 ID".into());
                            })
                            .child(
                                text("复制")
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent_ink),
                            ),
                    ),
            )
            .child(
                view()
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(p.bg_well)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        tabular_text(grouped_id)
                            .font_family("monospace")
                            .text_size(px(11.5))
                            .text_color(p.text_2),
                    ),
            ),
    );

    let relay_card = m3_expressive_card(1, 3, p).child(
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
                    .flex_col()
                    .gap(px(3.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        text("设为优先中继")
                            .text_size(px(14.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(
                        text(move || {
                            let (_, _, _, holds_genesis, preferred) = gov_state.get();
                            if !holds_genesis {
                                "仅创世设备可修改全网优先中继策略"
                            } else if preferred {
                                "已置顶于数据中继优先级表"
                            } else {
                                "直连受阻时优先经此设备转发数据"
                            }
                        })
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                    ),
            )
            .child(dynamic(move || {
                let (target, _, _, holds_genesis, preferred) = gov_state.get();
                let disabled = !holds_genesis || peer_vk.is_none() || target.is_none();
                m3_switch(
                    Some(SharedString::from("设为优先中继")),
                    move || preferred,
                    disabled,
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
            })),
    );

    let id_role = peer_id.clone();
    let role_card = m3_expressive_card(2, 3, p).child(
        view()
            .flex_col()
            .child(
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
                            .flex_col()
                            .gap(px(3.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("网络角色")
                                    .text_size(px(14.5))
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
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                            ),
                    )
                    .child(dynamic(move || {
                        let (target, _, can_manage, _, _) = gov_state.get();
                        let is_admin = target.as_ref().is_some_and(|d| d.administrator);
                        let lbl = if is_admin { "降为成员" } else { "设为管理员" };
                        button()
                            .accessibility_label(Some(SharedString::from(lbl)))
                            .disabled(!can_manage || target.is_none())
                            .min_h(px(48.0))
                            .px(px(16.0))
                            .rounded_full()
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border_strong)
                            .disabled_style(|s| s.opacity(0.45))
                            .items_center()
                            .justify_center()
                            .on_press(move || confirm_role.update(|v| *v = !*v))
                            .child(
                                text(lbl)
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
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
                    let id_go = id_exec.clone();
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(16.0))
                        .border_t_1()
                        .border_t_color(p.border)
                        .bg(p.bg_subtle)
                        .child(
                            text(if holds_genesis {
                                "本次角色变更需要创世签名，确认后将立即签署并同步。"
                            } else {
                                "本机未持有创世凭据：将先保存提案，待创世设备确认后生效。"
                            })
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                        )
                        .child(
                            view()
                                .flex_row()
                                .justify_end()
                                .gap(px(8.0))
                                .child(
                                    button()
                                        .accessibility_label(Some(SharedString::from("取消角色变更")))
                                        .min_h(px(48.0))
                                        .px(px(16.0))
                                        .rounded_full()
                                        .bg(p.bg_card)
                                        .border_1()
                                        .border_color(p.border_strong)
                                        .items_center()
                                        .justify_center()
                                        .on_press(move || confirm_role.set(false))
                                        .child(
                                            text("取消")
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        ),
                                )
                                .child(
                                    button()
                                        .accessibility_label(Some(SharedString::from("确认角色变更")))
                                        .disabled(!can_manage)
                                        .min_h(px(48.0))
                                        .px(px(18.0))
                                        .rounded_full()
                                        .bg(p.accent)
                                        .disabled_style(|s| s.opacity(0.45))
                                        .items_center()
                                        .justify_center()
                                        .on_press(move || {
                                            confirm_role.set(false);
                                            ui.send(Action::Manage(id_go.clone(), action));
                                        })
                                        .child(
                                            text(if holds_genesis { "签名并执行" } else { "保存提案" })
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.on_accent),
                                        ),
                                ),
                        )
                })
            })),
    );

    let pid_diag = peer_id.clone();
    let diag_btn = button()
        .accessibility_label(Some(SharedString::from("打开此设备的连接体检")))
        .w_full()
        .min_h(px(48.0))
        .px(px(16.0))
        .rounded_full()
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border_strong)
        .items_center()
        .justify_center()
        .on_press(move || ui.open_diag(Some(pid_diag.clone())))
        .child(
            text("打开连接体检")
                .text_size(px(14.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_1),
        );

    let id_remove = peer_id.clone();
    let remove_section = dynamic(move || {
        let (target, name, can_manage, holds_genesis, _) = gov_state.get();
        if !confirm_remove.get() {
            return button()
                .accessibility_label(Some(SharedString::from("撤销访问并移除此设备")))
                .disabled(!can_manage || target.is_none())
                .w_full()
                .min_h(px(48.0))
                .px(px(16.0))
                .rounded_full()
                .bg(p.red_soft)
                .border_1()
                .border_color(p.red_border)
                .disabled_style(|s| s.opacity(0.45))
                .items_center()
                .justify_center()
                .on_press(move || confirm_remove.set(true))
                .child(
                    text("撤销访问并移除此设备")
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.red_ink),
                )
                .into_element();
        }
        let target_is_admin = target.as_ref().is_some_and(|d| d.administrator);
        let id_go = id_remove.clone();
        view()
            .flex_col()
            .gap(px(10.0))
            .p(px(16.0))
            .rounded(px(24.0))
            .bg(p.red_soft)
            .border_1()
            .border_color(p.red_border)
            .child(
                text(format!("确认移除「{name}」？"))
                    .text_size(px(14.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.red_ink),
            )
            .child(
                text(if target_is_admin && !holds_genesis {
                    "该设备为管理员：将先保存移除提案，需在创世设备上确认后吊销凭据。"
                } else {
                    "将立即吊销该设备凭据并广播移除记录，对方需重新申请才可再次加入。"
                })
                .text_size(px(12.0))
                .text_color(p.red_ink),
            )
            .child(
                view()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("取消移除")))
                            .flex_1()
                            .min_h(px(48.0))
                            .rounded_full()
                            .bg(p.bg_card)
                            .border_1()
                            .border_color(p.border_strong)
                            .items_center()
                            .justify_center()
                            .on_press(move || confirm_remove.set(false))
                            .child(
                                text("取消")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("确认撤销并移除")))
                            .disabled(!can_manage)
                            .flex_1()
                            .min_h(px(48.0))
                            .rounded_full()
                            .bg(p.red)
                            .disabled_style(|s| s.opacity(0.45))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                confirm_remove.set(false);
                                ui.send(Action::Manage(id_go.clone(), DeviceAction::RemoveMember));
                                ui.close_overlay();
                            })
                            .child(
                                text("确认移除")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.on_red),
                            ),
                    ),
            )
            .into_element()
    });

    view()
        .flex_col()
        .gap(px(12.0))
        .px(px(16.0))
        .pt(px(2.0))
        .pb(px(24.0))
        .child(header)
        .child(
            view()
                .flex_col()
                .gap(px(2.0))
                .child(fingerprint_card)
                .child(relay_card)
                .child(role_card),
        )
        .child(diag_btn)
        .child(remove_section)
        .into_element()
}

//! Android 16 Material 3 Expressive native shell:
//! - `render_screen`: M3 TopAppBar (Edge-to-Edge `pt_safe_area()`, hidden on
//!   `Route::SettingsPage(_)`), global fault slot, active route content, Extended FAB on
//!   `Route::Devices`, persistent 68dp M3 NavigationBar (3 -> 4 -> 5 dynamic tabs with
//!   `primary_container` 64x32 pill indicator and `pb_safe_area()`), unsaved access-policy
//!   confirmation `m3_bottom_sheet`, and global overlay/toast layers.
//! - `render_local_host_page`: Android-only 4-item local capabilities accordion (desktop KVM
//!   excluded) with 2dp-gap M3 Expressive segmented cards (24dp outer / 6dp inner radii,
//!   zero list chevrons), inline real sub-preferences and per-device switches, and 52x32 M3
//!   wide-track switches (`>= 48x48dp` touch targets).
//! - `render_day0_shell`: Edge-to-Edge Android 16 Day-0 onboarding shell with status/nav
//!   safe-area clearance and clean brand header.

use std::rc::Rc;

use miocube_types::{
    NodeId,
    host_ipc::{AclService, LocalApiAccessTier},
    notifications::NotificationPreviewPolicy as Preview,
};
use nsh_base::button;
use nsh_core::{
    BoxShadow, Color,
    element::{AnyElement, dynamic, set_interval, when},
    prelude::*,
};

use crate::{
    AddDeviceSheetPage, NotifSheetPage, Overlay, Route, SettingsSheetPage, Ui,
    diag_slots::{
        DiagStepTone, PeerHealthTone, capability_fault_hint, evaluate_topbar_health,
        peer_health_badge,
    },
    node::{Action, Snapshot},
    settings_sheet_v4::acl_peer_allowed,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{UiPalette, m3_bottom_sheet},
};

/// Mobile-supported local host capabilities on Android (4 services; desktop KVM excluded).
pub(crate) const ANDROID_LOCAL_SERVICES: [AclService; 4] = [
    AclService::DesktopStream,
    AclService::Clipboard,
    AclService::Notifications,
    AclService::Files,
];

/// Android 16 Material 3 Expressive 2dp-gap segmented card shell:
/// first card: 24dp top / 6dp bottom; middle cards: 6dp; last card: 6dp top / 24dp bottom.
pub(crate) fn m3_expressive_card(index: usize, total: usize, p: UiPalette) -> View {
    let top_r = if index == 0 { 24.0 } else { 6.0 };
    let bot_r = if index + 1 >= total { 24.0 } else { 6.0 };
    view()
        .w_full()
        .rounded_t(px(top_r))
        .rounded_b(px(bot_r))
        .bg(p.bg_card)
        .overflow_hidden()
}

/// Material 3 `52x32` wide-track switch inside a `>= 52x48dp` accessible touch target:
/// - ON: `p.accent` track, `24x24` `p.on_accent` thumb with centered `✓` check icon.
/// - OFF: `2px` `p.switch_off_border` outline track on `p.bg_hover`, `16x16` `p.switch_off_border` thumb.
pub(crate) fn m3_switch(
    label: Option<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    let checked = Rc::new(checked);
    let checked_bg = checked.clone();
    let checked_border = checked.clone();
    let checked_thumb = checked.clone();
    let checked_press = checked.clone();

    let mut btn = button()
        .min_w(px(52.0))
        .min_h(px(48.0))
        .flex_shrink_0()
        .rounded_full()
        .flex_row()
        .items_center()
        .justify_center()
        .bg(Color::TRANSPARENT)
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.42))
        .active(|s| s.opacity(0.85))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            if !disabled {
                on_toggle(!checked_press());
            }
        });
    if let Some(a11y) = label {
        btn = btn.accessibility_label(Some(a11y));
    }

    btn.child(
        view()
            .w(px(52.0))
            .h(px(32.0))
            .flex_shrink_0()
            .rounded_full()
            .border_2()
            .flex_row()
            .items_center()
            .bg(move || {
                if checked_bg() {
                    p.accent
                } else {
                    p.bg_hover
                }
            })
            .border_color(move || {
                if checked_border() {
                    p.accent
                } else {
                    p.switch_off_border
                }
            })
            .child(dynamic(move || {
                if checked_thumb() {
                    view()
                        .size(px(24.0))
                        .ml(px(22.0))
                        .rounded_full()
                        .bg(p.on_accent)
                        .items_center()
                        .justify_center()
                        .child(icon_view(UiIcon::Check, 13.0, p.accent))
                } else {
                    view()
                        .size(px(16.0))
                        .ml(px(6.0))
                        .rounded_full()
                        .bg(p.switch_off_border)
                }
            })),
    )
    .into_element()
}

/// Top-level Android 16 Material 3 Expressive screen shell.
pub(crate) fn render_screen(ui: Ui, p: UiPalette) -> AnyElement {
    let show_top_bar = computed(move || {
        matches!(
            ui.route.get(),
            Route::Devices | Route::LocalHost | Route::Dev | Route::Mesh
        )
    });
    let show_fab = computed(move || ui.route.get() == Route::Devices);
    let fault_banner_kind = computed(move || {
        let summary = evaluate_topbar_health(ui);
        if !summary.has_blocking_fault {
            return None;
        }
        match summary.pill_label.as_str() {
            "后台服务未运行" => {
                let service_attached = ui.state.with(|s| s.runtime_mode.is_service_attached());
                Some(AndroidFaultBanner::ServiceDown { service_attached })
            }
            "未连接网络" => {
                let dismissed = ui
                    .dismissed_global_banners
                    .with(|set| set.contains("banner:no_interface"));
                (!dismissed).then_some(AndroidFaultBanner::NoInterface)
            }
            "需网络认证" => {
                let dismissed = ui
                    .dismissed_global_banners
                    .with(|set| set.contains("banner:captive_portal"));
                (!dismissed).then_some(AndroidFaultBanner::CaptivePortal)
            }
            _ => None,
        }
    });
    let home_relay_strip_state = computed(move || {
        if ui.route.get() != Route::Devices {
            return None;
        }
        home_relay_status_target(ui)
    });
    let home_relay_peer = computed(move || {
        home_relay_strip_state.with(|opt| opt.as_ref().map(|(id, _, _)| id.clone()))
    });

    let main_stage = view()
        .relative()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .overflow_hidden()
        .child(dynamic(move || {
            fault_banner_kind
                .get()
                .map(|kind| render_android_fault_banner(ui, kind, p))
        }))
        .child(dynamic(move || {
            home_relay_peer.get().map(|peer_id| {
                render_home_relay_status_strip(ui, peer_id, home_relay_strip_state, p)
            })
        }))
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .overflow_hidden()
                .child(dynamic(move || ui.route_page(ui.route.get(), p))),
        )
        .child(when(
            move || show_fab.get(),
            move || extended_add_device_fab(ui, p),
        ));

    view()
        .relative()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .child(when(
            move || show_top_bar.get(),
            move || top_app_bar(ui, p),
        ))
        .child(main_stage)
        .child(when(
            move || ui.developer_debug.get(),
            move || crate::diagnostics::strip(ui),
        ))
        .child(navigation_bar(ui, p))
        .child(crate::shell_overlays_v4::render_live_pill(ui, p))
        .child(ui.floating_toast(p))
        .child(ui.global_privacy_layer(p))
        .child(dynamic(move || {
            ui.overlay.get().map(|ov| ui.overlay_view(ov, p))
        }))
        .child(dynamic(move || {
            ui.pending_leave_route
                .get()
                .map(|target| pending_leave_confirm_sheet(ui, target, p))
        }))
        .into_element()
}

fn pending_leave_confirm_sheet(ui: Ui, target: Route, p: UiPalette) -> AnyElement {
    let stay = move || ui.pending_leave_route.set(None);
    let discard_target = target.clone();
    let body = view()
        .flex_col()
        .gap(px(14.0))
        .child(
            text("当前「接入策略」中有尚未保存的修改。直接离开将会放弃这些更改，确定继续吗？")
                .text_size(px(13.5))
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap(px(10.0))
                .pt(px(4.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("继续编辑")))
                        .min_h(px(48.0))
                        .min_w(px(48.0))
                        .px(px(18.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .hover(move |s| s.bg(p.bg_hover))
                        .active(|s| s.opacity(0.84))
                        .items_center()
                        .justify_center()
                        .on_press(stay)
                        .child(
                            text("继续编辑")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("放弃修改并离开")))
                        .min_h(px(48.0))
                        .min_w(px(48.0))
                        .px(px(18.0))
                        .rounded_full()
                        .bg(p.red_soft)
                        .border_1()
                        .border_color(p.red_border)
                        .hover(move |s| s.bg(p.red_hover))
                        .active(|s| s.opacity(0.86))
                        .items_center()
                        .justify_center()
                        .on_press(move || {
                            let reopen_diag = ui.route.get_untracked()
                                == Route::SettingsPage(SettingsSheetPage::RelayFromDiag)
                                && ui.settings_relay_return_route.get_untracked().as_ref()
                                    == Some(&discard_target);
                            ui.net_policy_dirty.set(false);
                            ui.settings_relay_return_route.set(None);
                            ui.force_navigate(discard_target.clone());
                            if reopen_diag {
                                ui.open_diag(None);
                            }
                        })
                        .child(
                            text("放弃并离开")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.red_ink),
                        ),
                ),
        )
        .into_element();

    m3_bottom_sheet(
        &p,
        Some("尚未保存接入策略".to_owned()),
        body,
        move || ui.pending_leave_route.set(None),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AndroidFaultBanner {
    ServiceDown { service_attached: bool },
    NoInterface,
    CaptivePortal,
}

fn render_android_fault_banner(ui: Ui, kind: AndroidFaultBanner, p: UiPalette) -> View {
    let (is_red, title, detail, primary_label, dismiss_key): (
        bool,
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
    ) = match kind {
        AndroidFaultBanner::ServiceDown { .. } => (
            true,
            "后台服务未运行",
            "无法连接到 MioCube 后台服务，跨设备同步暂不可用。",
            {
                #[cfg(windows)]
                {
                    "启动服务"
                }
                #[cfg(not(windows))]
                {
                    "立即重连"
                }
            },
            None,
        ),
        AndroidFaultBanner::NoInterface => (
            true,
            "未检测到 Wi-Fi 或有线网络",
            "请连接 Wi-Fi 或网线，恢复后自动重连设备。",
            "重新检测",
            Some("banner:no_interface"),
        ),
        AndroidFaultBanner::CaptivePortal => (
            false,
            "当前 Wi-Fi 需要网页登录认证",
            "请先在浏览器完成认证登录，再点击重新检测。",
            "重新检测",
            Some("banner:captive_portal"),
        ),
    };

    let (bg, border, ink, btn_bg, btn_fg) = if is_red {
        (p.red_soft, p.red_border, p.red_ink, p.red, p.on_red)
    } else {
        (
            p.amber_soft,
            p.amber_border,
            p.amber_ink,
            p.bg_elevated,
            p.amber_ink,
        )
    };

    let mut action_btn = button()
        .accessibility_label(Some(SharedString::from(primary_label)))
        .flex_shrink_0()
        .min_h(px(48.0))
        .min_w(px(48.0))
        .px(px(16.0))
        .rounded_full()
        .bg(btn_bg)
        .items_center()
        .justify_center()
        .active(|s| s.opacity(0.84))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || match kind {
            AndroidFaultBanner::ServiceDown {
                #[cfg(windows)]
                service_attached,
                #[cfg(not(windows))]
                service_attached: _,
            } => {
                #[cfg(windows)]
                if service_attached {
                    ui.send(Action::ControlBackgroundService(true));
                } else {
                    ui.send(Action::Retry);
                }
                #[cfg(not(windows))]
                ui.send(Action::Retry);
            }
            AndroidFaultBanner::NoInterface | AndroidFaultBanner::CaptivePortal => {
                ui.send(Action::RunNetcheck);
            }
        })
        .child(
            text(primary_label)
                .tabular_nums()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(btn_fg),
        );
    if !is_red {
        action_btn = action_btn.border_1().border_color(p.amber_border);
    }

    let mut controls = view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(6.0))
        .child(action_btn);

    if let Some(key) = dismiss_key {
        controls = controls.child(
            button()
                .accessibility_label(Some(SharedString::from("关闭此提示")))
                .size(px(48.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(if is_red { p.red_border } else { p.amber_border }))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .items_center()
                .justify_center()
                .on_press(move || ui.dismiss_global_banner(key.to_owned()))
                .child(icon_view(UiIcon::Close, 16.0, ink)),
        );
    }

    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .mx(px(16.0))
        .mt(px(6.0))
        .mb(px(4.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(20.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .flex_1()
                .min_w(px(180.0))
                .child(icon_view(UiIcon::Warning, 16.0, ink))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text(title)
                                .tabular_nums()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ink)
                                .truncate(),
                        )
                        .child(
                            text(detail)
                                .tabular_nums()
                                .text_size(px(11.5))
                                .text_color(ink)
                                .truncate(),
                        ),
                ),
        )
        .child(controls)
}

fn home_relay_status_target(ui: Ui) -> Option<(String, String, String)> {
    let (paused, non_own_peers) = ui.state.with(|s| {
        if s.network_paused {
            return (true, Vec::new());
        }
        let peers: Vec<(String, String)> = s
            .devices
            .iter()
            .filter(|d| !d.own)
            .map(|dev| {
                let name = dev
                    .display_name
                    .clone()
                    .unwrap_or_else(|| crate::short_id(&dev.id).to_owned());
                (dev.id.clone(), name)
            })
            .collect();
        (false, peers)
    });

    if paused {
        return None;
    }

    non_own_peers.into_iter().find_map(|(id, name)| {
        let badge = peer_health_badge(ui, &id);
        let route_label = ui.snapshot_peer_route_label(&id);
        let is_relay = badge.tone == PeerHealthTone::SlowRelay
            || badge.label.contains("中继")
            || badge.label.contains("中转")
            || route_label
                .as_deref()
                .is_some_and(|r| r.contains("中继") || r.contains("中转"));
        if is_relay {
            let detail = route_label
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| {
                    if badge.label.trim().is_empty() {
                        "中继连接".to_owned()
                    } else {
                        badge.label
                    }
                });
            Some((id, name, detail))
        } else {
            None
        }
    })
}

fn render_home_relay_status_strip(
    ui: Ui,
    peer_id: String,
    strip_state: Memo<Option<(String, String, String)>>,
    p: UiPalette,
) -> View {
    let diag_peer = peer_id.clone();
    let reprobe_peer = peer_id;

    view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .mx(px(16.0))
        .mt(px(4.0))
        .mb(px(2.0))
        .px(px(6.0))
        .min_h(px(52.0))
        .rounded(px(18.0))
        .bg(p.amber_soft)
        .border_1()
        .border_color(p.amber_border)
        .child(
            button()
                .accessibility_label(Some(SharedString::from("查看此设备连接诊断与中继状态")))
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(48.0))
                .px(px(8.0))
                .rounded(px(14.0))
                .bg(Color::TRANSPARENT)
                .active(|s| s.opacity(0.8))
                .on_press(move || {
                    ui.open_diag(Some(diag_peer.clone()));
                })
                .child(view().size(px(8.0)).flex_shrink_0().rounded_full().bg(p.amber))
                .child(
                    text(move || {
                        strip_state.with(|opt| {
                            opt.as_ref()
                                .map(|(_, name, path)| format!("{name} · {path}"))
                                .unwrap_or_default()
                        })
                    })
                    .tabular_nums()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.amber_ink)
                    .truncate()
                    .flex_1()
                    .min_w(px(0.0)),
                ),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from("重新探测直连")))
                .flex_shrink_0()
                .min_h(px(48.0))
                .min_w(px(48.0))
                .px(px(6.0))
                .rounded_full()
                .bg(Color::TRANSPARENT)
                .active(|s| s.opacity(0.84))
                .items_center()
                .justify_center()
                .on_press(move || {
                    ui.send(Action::ReprobeMemberDirect {
                        peer_id: reprobe_peer.clone(),
                    });
                })
                .child(
                    view()
                        .h(px(34.0))
                        .px(px(12.0))
                        .rounded_full()
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.amber_border)
                        .items_center()
                        .justify_center()
                        .child(
                            text("重测直连")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.amber_ink),
                        ),
                ),
        )
}

fn top_app_bar(ui: Ui, p: UiPalette) -> View {
    let title = computed(move || match ui.route.get() {
        Route::LocalHost => "本机能力",
        Route::Dev => "开发",
        Route::Mesh => "虚拟私网",
        _ => "我的设备",
    });

    let status_pill_state = computed(move || {
        let summary = evaluate_topbar_health(ui);
        let (dot, bg, border, ink) = match summary.tone {
            DiagStepTone::Red => (p.red, p.red_soft, p.red_border, p.red_ink),
            DiagStepTone::Amber => (p.amber, p.amber_soft, p.amber_border, p.amber_ink),
            DiagStepTone::BlueInfo => (p.accent, p.primary_container, p.accent_border, p.on_primary_container),
            DiagStepTone::Green => (p.green, p.bg_subtle, p.border, p.text_1),
            DiagStepTone::Muted => (p.dot_offline, p.bg_subtle, p.border, p.text_2),
        };
        (
            summary.pill_label,
            dot,
            bg,
            border,
            ink,
            summary.has_blocking_fault,
        )
    });

    let unread_notifs = computed(move || ui.notification_badge_count());

    let status_pill = dynamic(move || {
        let (label, dot_color, bg, border, ink, is_fault) = status_pill_state.get();
        button()
            .accessibility_label(Some(SharedString::from("状态与连接体检")))
            .min_h(px(48.0))
            .min_w(px(48.0))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .bg(Color::TRANSPARENT)
            .active(|s| s.opacity(0.84))
            .on_press(move || {
                if is_fault {
                    ui.open_diag(None);
                } else if ui.overlay.get_untracked() == Some(Overlay::StatusPopover) {
                    ui.close_overlay();
                } else {
                    ui.overlay.set(Some(Overlay::StatusPopover));
                }
            })
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(36.0))
                    .px(px(12.0))
                    .rounded_full()
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .child(view().size(px(8.0)).flex_shrink_0().rounded_full().bg(dot_color))
                    .child(
                        text(label)
                            .tabular_nums()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink),
                    ),
            )
    });

    let notif_btn = button()
        .accessibility_label(Some(SharedString::from("跨设备通知")))
        .relative()
        .size(px(48.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(Color::TRANSPARENT)
        .items_center()
        .justify_center()
        .active(|s| s.opacity(0.84))
        .on_press(move || {
            if matches!(ui.overlay.get_untracked(), Some(Overlay::NotifOpts(_))) {
                ui.close_overlay();
            } else {
                ui.overlay
                    .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
            }
        })
        .child(
            view()
                .size(px(40.0))
                .rounded_full()
                .bg(p.bg_subtle)
                .items_center()
                .justify_center()
                .child(icon_view(UiIcon::Bell, 19.0, p.text_1)),
        )
        .child(when(
            move || unread_notifs.get() > 0,
            move || {
                view()
                    .absolute()
                    .top(px(4.0))
                    .right(px(4.0))
                    .min_w(px(18.0))
                    .h(px(18.0))
                    .px(px(4.0))
                    .rounded_full()
                    .bg(p.red)
                    .items_center()
                    .justify_center()
                    .child(
                        text(move || {
                            let n = unread_notifs.get();
                            if n > 99 {
                                "99+".to_owned()
                            } else {
                                n.to_string()
                            }
                        })
                        .tabular_nums()
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.on_red),
                    )
            },
        ));

    view()
        .flex_col()
        .flex_shrink_0()
        .pt_safe_area()
        .bg(p.bg_canvas)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .min_h(px(60.0))
                .pl(px(16.0))
                .pr(px(10.0))
                .child(
                    text(move || title.get())
                        .text_size(px(22.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.0)),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(4.0))
                        .child(status_pill)
                        .child(notif_btn),
                ),
        )
}

fn extended_add_device_fab(ui: Ui, p: UiPalette) -> View {
    let requests = computed(move || {
        ui.state
            .with(|s| if s.administrator { s.requests.len() } else { 0 })
    });

    view()
        .absolute()
        .right(px(16.0))
        .bottom(px(16.0))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("添加设备")))
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .min_w(px(56.0))
                .min_h(px(56.0))
                .px(px(18.0))
                .rounded(px(16.0))
                .bg(p.accent)
                .hover(move |s| s.bg(p.accent_hover))
                .active(|s| s.opacity(0.88))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .shadow([BoxShadow {
                    offset_y: px(6.0),
                    blur: px(16.0),
                    color: crate::theme_v4::fab_shadow_color(),
                    ..BoxShadow::default()
                }])
                .on_press(move || {
                    ui.overlay
                        .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)));
                    let can_invite = ui.state.with_untracked(|s| {
                        s.administrator
                            && !matches!(s.service_access_tier, Some(LocalApiAccessTier::ReadOnly))
                    });
                    if can_invite {
                        ui.send(Action::Invite);
                    }
                })
                .child(icon_view(UiIcon::Plus, 19.0, p.on_accent))
                .child(
                    text(move || {
                        let n = requests.get();
                        if n > 0 {
                            format!("添加设备 ({n})")
                        } else {
                            "添加设备".to_owned()
                        }
                    })
                    .tabular_nums()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.on_accent),
                ),
        )
}

fn navigation_bar(ui: Ui, p: UiPalette) -> AnyElement {
    dynamic(move || {
        let mut tabs: Vec<(&'static str, UiIcon, Route)> = vec![
            ("设备", UiIcon::Devices, Route::Devices),
            ("本机", UiIcon::HostSliders, Route::LocalHost),
        ];
        if ui.dev_lens_enabled.get() {
            tabs.push(("开发", UiIcon::Terminal, Route::Dev));
        }
        if ui.mesh_lens_enabled.get() {
            tabs.push(("私网", UiIcon::Mesh, Route::Mesh));
        }
        tabs.push((
            "设置",
            UiIcon::Settings,
            Route::SettingsPage(SettingsSheetPage::Root),
        ));

        let mut row = view()
            .flex_row()
            .items_center()
            .min_h(px(68.0))
            .px(px(6.0));

        for (label, icon, target) in tabs {
            let target_match = target.clone();
            let active = computed(move || {
                let root = ui.route.with(Route::root);
                match (&root, &target_match) {
                    (Route::SettingsPage(_) | Route::Settings, Route::SettingsPage(_)) => true,
                    _ => root == target_match,
                }
            });
            let dest = target.clone();
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from(label)))
                    .selected(active)
                    .flex_1()
                    .min_w(px(48.0))
                    .min_h(px(64.0))
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .bg(Color::TRANSPARENT)
                    .active(|s| s.opacity(0.8))
                    .on_press(move || ui.navigate(dest.clone()))
                    .child(dynamic(move || {
                        let is_active = active.get();
                        view()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(px(4.0))
                            .w_full()
                            .child(
                                view()
                                    .w(px(64.0))
                                    .max_w(relative(0.88))
                                    .h(px(32.0))
                                    .rounded_full()
                                    .items_center()
                                    .justify_center()
                                    .bg(if is_active {
                                        p.primary_container
                                    } else {
                                        Color::TRANSPARENT
                                    })
                                    .child(icon_view(
                                        icon,
                                        20.0,
                                        if is_active {
                                            p.on_primary_container
                                        } else {
                                            p.text_2
                                        },
                                    )),
                            )
                            .child(
                                text(label)
                                    .text_size(px(11.5))
                                    .font_weight(if is_active {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if is_active { p.text_1 } else { p.text_2 }),
                            )
                    })),
            );
        }

        view()
            .flex_col()
            .flex_shrink_0()
            .bg(p.bg_rail)
            .border_t_1()
            .border_t_color(p.border)
            .pb_safe_area()
            .child(row)
    })
    .into_element()
}

// ============================================================================
// Android `本机` Tab Page (`render_local_host_page`) — 4-Card M3 Accordion
// ============================================================================

fn local_service_denied_count(snapshot: &Snapshot, service: AclService) -> usize {
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == service))
        .map(|row| row.peer_rules.values().filter(|&&allowed| !allowed).count())
        .unwrap_or(0)
}

fn preview_policy_label(policy: Preview) -> &'static str {
    match policy {
        Preview::Always => "始终显示内容",
        Preview::WhenUnlocked => "解锁后预览",
        Preview::Never => "仅显示来源",
    }
}

fn android_peer_service_allowed(
    s: &Snapshot,
    peer_node_id: Option<NodeId>,
    service: AclService,
) -> bool {
    let acl_row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|r| r.service == service));
    match (acl_row, peer_node_id) {
        (Some(row), Some(nid)) => acl_peer_allowed(row.members_default_allow, &row.peer_rules, &nid),
        _ => false,
    }
}

fn dispatch_android_peer_acl(
    ui: Ui,
    peer_id: &str,
    peer_node_id: Option<NodeId>,
    service: AclService,
    allowed: bool,
) {
    if let Some(nid) = peer_node_id {
        ui.send(Action::SetLocalServicePeerRule {
            service,
            peer: nid,
            allowed,
        });
    } else if service == AclService::Clipboard {
        ui.send(Action::ClipboardAccess(peer_id.to_owned(), allowed));
    }
}

/// Android `本机` Tab page: renders ONLY the 4 mobile-supported local capabilities
/// (`DesktopStream`, `Clipboard`, `Notifications`, `Files`) in an Android 16 Material 3
/// Expressive 2dp-gap accordion card group (single-card expand via `ui.local_host_expanded`),
/// with inline real sub-preferences and per-device switches, zero list chevrons, zero KVM.
pub(crate) fn render_local_host_page(ui: Ui, p: UiPalette) -> AnyElement {
    let paused = computed(move || ui.state.with(|s| s.network_paused));
    let enabled_count = computed(move || {
        if paused.get() {
            return 0usize;
        }
        ANDROID_LOCAL_SERVICES
            .iter()
            .filter(|&&svc| ui.daily_service_enabled(svc))
            .count()
    });

    let mute_tick = signal(0u64);
    set_interval(std::time::Duration::from_secs(30), move || {
        mute_tick.update(|n| *n = n.wrapping_add(1));
    });

    let total = ANDROID_LOCAL_SERVICES.len();
    let mut group = view().flex_col().gap(px(2.0));
    for (idx, svc) in ANDROID_LOCAL_SERVICES.into_iter().enumerate() {
        group = group.child(local_service_expressive_row(
            ui, svc, idx, total, paused, mute_tick, p,
        ));
    }

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .child(
            view()
                .flex_col()
                .gap(px(12.0))
                .px(px(16.0))
                .pt(px(4.0))
                .pb(px(96.0))
                .child(
                    text(move || {
                        if paused.get() {
                            "同步已暂停 · 恢复同步后以下本机能力自动生效".to_owned()
                        } else {
                            format!(
                                "已开启 {} / {} 项本机能力 · 点选卡片展开偏好与设备放行",
                                enabled_count.get(),
                                total
                            )
                        }
                    })
                    .tabular_nums()
                    .text_size(px(12.5))
                    .text_color(p.text_2)
                    .px(px(4.0)),
                )
                .child(when(
                    move || paused.get(),
                    move || {
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .px(px(16.0))
                            .py(px(10.0))
                            .rounded(px(20.0))
                            .bg(p.amber_soft)
                            .border_1()
                            .border_color(p.amber_border)
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(icon_view(UiIcon::Pause, 16.0, p.amber_ink))
                                    .child(
                                        text("全部跨设备同步已暂停")
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.amber_ink),
                                    ),
                            )
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("恢复同步")))
                                    .min_h(px(48.0))
                                    .min_w(px(48.0))
                                    .px(px(16.0))
                                    .rounded_full()
                                    .bg(p.accent)
                                    .hover(move |s| s.bg(p.accent_hover))
                                    .items_center()
                                    .justify_center()
                                    .on_press(move || ui.send(Action::ResumeNetwork))
                                    .child(
                                        text("恢复同步")
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.on_accent),
                                    ),
                            )
                    },
                ))
                .child(group),
        )
        .into_element()
}

fn local_service_expressive_row(
    ui: Ui,
    service: AclService,
    index: usize,
    total: usize,
    paused: Memo<bool>,
    mute_tick: Signal<u64>,
    p: UiPalette,
) -> View {
    let (icon, title) = match service {
        AclService::DesktopStream => (UiIcon::Monitor, "远程桌面"),
        AclService::Clipboard => (UiIcon::Clipboard, "通用剪贴板"),
        AclService::Notifications => (UiIcon::Bell, "跨设备通知"),
        AclService::Files => (UiIcon::File, "接收文件"),
        _ => (UiIcon::Activity, "本机能力"),
    };

    let expanded = computed(move || ui.local_host_expanded.get() == Some(service));

    let row_state = computed(move || {
        let is_paused = paused.get();
        let fault = capability_fault_hint(ui, service);
        match service {
            AclService::DesktopStream => {
                let enabled = ui.daily_service_enabled(AclService::DesktopStream);
                let active_viewer_id = ui.snapshot_desktop_stream_active_viewer();
                let (supported, viewer_name, denied) = ui.state.with(|s| {
                    let acl_row = s
                        .host_features
                        .as_ref()
                        .and_then(|f| f.local_acl.as_ref())
                        .and_then(|acl| {
                            acl.services
                                .iter()
                                .find(|r| r.service == AclService::DesktopStream)
                        });
                    let supported = acl_row.map(|r| r.supported).unwrap_or(true);
                    let viewer = active_viewer_id
                        .as_deref()
                        .map(|peer| crate::peer_label(&s.devices, peer));
                    let denied = local_service_denied_count(s, AclService::DesktopStream);
                    (supported, viewer, denied)
                });
                let subtitle = if is_paused {
                    "已暂停".to_owned()
                } else if !supported {
                    "当前平台暂不支持".to_owned()
                } else if let Some(who) = viewer_name {
                    format!("{who} 正在观看")
                } else if !enabled {
                    "已关闭".to_owned()
                } else if denied > 0 {
                    format!("同网可连 · 已排除 {denied} 台")
                } else {
                    "已开启 · 同网成员可连".to_owned()
                };
                (supported, enabled, subtitle, fault)
            }
            AclService::Clipboard => {
                let (present, enabled, allowed, default_allow, denied) = ui.state.with(|s| {
                    let denied = local_service_denied_count(s, AclService::Clipboard);
                    let default_allow = s
                        .host_features
                        .as_ref()
                        .and_then(|f| f.local_acl.as_ref())
                        .and_then(|acl| {
                            acl.services
                                .iter()
                                .find(|r| r.service == AclService::Clipboard)
                        })
                        .is_some_and(|r| r.members_default_allow);
                    s.clipboard
                        .as_ref()
                        .map(|c| (true, c.enabled(), c.allowed_count(), default_allow, denied))
                        .unwrap_or((false, false, 0, default_allow, denied))
                });
                let subtitle = if is_paused {
                    "已暂停".to_owned()
                } else if !present {
                    "暂不可用".to_owned()
                } else if !enabled {
                    "已关闭".to_owned()
                } else if denied > 0 {
                    format!("同网互通 · 已排除 {denied} 台")
                } else if default_allow || allowed > 0 {
                    "文本、图片与文件接力".to_owned()
                } else {
                    "已开启 · 展开管理授权设备".to_owned()
                };
                (present, enabled, subtitle, fault)
            }
            AclService::Notifications => {
                let active = ui.state.with(crate::notifications_v3::active);
                let configured = ui.daily_service_enabled(AclService::Notifications);
                let unread = ui.notification_badge_count();
                let denied = ui
                    .state
                    .with(|s| local_service_denied_count(s, AclService::Notifications));
                let _ = mute_tick.get();
                let subtitle = if is_paused {
                    "已暂停".to_owned()
                } else if !active {
                    "待联机 · 上线后就绪".to_owned()
                } else if !configured {
                    "已关闭".to_owned()
                } else if ui.is_muted_now() {
                    let mins = ui.muted_remaining_minutes();
                    format!("静音 · 剩 {mins} 分钟")
                } else {
                    let preview = preview_policy_label(ui.notifications.preview.get());
                    if unread > 0 {
                        format!("{unread} 条待处理 · {preview}")
                    } else if denied > 0 {
                        format!("{preview} · 排除 {denied} 台")
                    } else {
                        preview.to_owned()
                    }
                };
                (active, active && configured, subtitle, fault)
            }
            AclService::Files => {
                let enabled = ui.daily_service_enabled(AclService::Files);
                let folder = ui
                    .snapshot_files_receive_folder()
                    .unwrap_or_else(|| "系统下载".to_owned());
                let active_transfers = ui.snapshot_files_active_count();
                let (supported, denied) = ui.state.with(|s| {
                    let acl_row = s
                        .host_features
                        .as_ref()
                        .and_then(|f| f.local_acl.as_ref())
                        .and_then(|acl| {
                            acl.services.iter().find(|r| r.service == AclService::Files)
                        });
                    let supported = acl_row.map(|r| r.supported).unwrap_or(true);
                    let denied = local_service_denied_count(s, AclService::Files);
                    (supported, denied)
                });
                let subtitle = if is_paused {
                    "已暂停".to_owned()
                } else if !supported {
                    "当前平台暂不支持".to_owned()
                } else if !enabled {
                    "已关闭".to_owned()
                } else if active_transfers > 0 {
                    format!("{active_transfers} 个传输中 · 存至 {folder}")
                } else if denied > 0 {
                    format!("存至 {folder} · 排除 {denied} 台")
                } else {
                    format!("存至 {folder}")
                };
                (supported, enabled, subtitle, fault)
            }
            _ => (false, false, "暂不支持".to_owned(), fault),
        }
    });

    let active_on = computed(move || !paused.get() && row_state.with(|s| s.1));

    m3_expressive_card(index, total, p)
        .opacity(move || if paused.get() { 0.72_f32 } else { 1.0_f32 })
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .min_h(px(72.0))
                .pr(px(12.0))
                .gap(px(6.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from(format!("展开或收起{title}"))))
                        .flex_row()
                        .items_center()
                        .gap(px(14.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .min_h(px(72.0))
                        .pl(px(16.0))
                        .pr(px(6.0))
                        .py(px(12.0))
                        .bg(Color::TRANSPARENT)
                        .hover(move |s| s.bg(p.bg_hover))
                        .active(|s| s.opacity(0.84))
                        .on_press(move || {
                            ui.local_host_expanded.update(|cur| {
                                *cur = if *cur == Some(service) {
                                    None
                                } else {
                                    Some(service)
                                };
                            });
                        })
                        .child(dynamic(move || {
                            let has_fault = row_state.with(|s| s.3.is_some());
                            let is_on = active_on.get();
                            let (bg, fg) = if has_fault {
                                (p.amber_soft, p.amber_ink)
                            } else if is_on {
                                (p.primary_container, p.on_primary_container)
                            } else {
                                (p.bg_subtle, p.text_3)
                            };
                            view()
                                .size(px(42.0))
                                .flex_shrink_0()
                                .rounded(px(14.0))
                                .bg(bg)
                                .items_center()
                                .justify_center()
                                .child(icon_view(icon, 20.0, fg))
                        }))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    text(title)
                                        .text_size(px(15.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_1)
                                        .truncate(),
                                )
                                .child(
                                    text(move || row_state.with(|s| s.2.clone()))
                                        .tabular_nums()
                                        .text_size(px(12.5))
                                        .text_color(p.text_2)
                                        .truncate(),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    let (supported, enabled, _, _) = row_state.get();
                    let disabled = paused.get() || !supported;
                    m3_switch(
                        Some(SharedString::from(format!("开关{title}"))),
                        move || active_on.get(),
                        disabled,
                        move |_| {
                            ui.set_daily_service_enabled(service, !enabled);
                        },
                        p,
                    )
                })),
        )
        .child(dynamic(move || {
            row_state.with(|s| s.3.clone()).map(|fault| {
                let fault_key = fault.fault_key;
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .mx(px(12.0))
                    .mb(px(10.0))
                    .pl(px(10.0))
                    .pr(px(4.0))
                    .min_h(px(48.0))
                    .rounded(px(16.0))
                    .bg(p.amber_soft)
                    .border_1()
                    .border_color(p.amber_border)
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "{} · {}",
                                fault.summary, fault.action_label
                            ))))
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .min_h(px(48.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || match service {
                                AclService::Files => ui.overlay.set(Some(Overlay::FilesOpts)),
                                AclService::Notifications => ui
                                    .overlay
                                    .set(Some(Overlay::NotifOpts(NotifSheetPage::Root))),
                                _ => ui.open_diag(None),
                            })
                            .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(p.amber))
                            .child(
                                text(fault.summary)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.amber_ink)
                                    .truncate()
                                    .flex_1()
                                    .min_w(px(0.0)),
                            )
                            .child(
                                text(fault.action_label)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent_ink)
                                    .flex_shrink_0(),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("不再提示此异常")))
                            .size(px(48.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(Color::TRANSPARENT)
                            .hover(move |s| s.bg(p.bg_hover))
                            .items_center()
                            .justify_center()
                            .on_press(move || ui.dismiss_capability_fault(fault_key.clone()))
                            .child(icon_view(UiIcon::Close, 16.0, p.amber_ink)),
                    )
            })
        }))
        .child(when(
            move || expanded.get(),
            move || local_service_accordion_body(ui, service, active_on, paused, mute_tick, p),
        ))
}

fn local_service_accordion_body(
    ui: Ui,
    service: AclService,
    active_on: Memo<bool>,
    paused: Memo<bool>,
    mute_tick: Signal<u64>,
    p: UiPalette,
) -> View {
    let subprefs = computed(move || ui.state.with(Snapshot::effective_daily_subprefs));

    let subpref_section: Option<AnyElement> = match service {
        AclService::DesktopStream => Some(
            dynamic(move || {
                let viewer = ui.snapshot_desktop_stream_active_viewer().map(|id| {
                    ui.state
                        .with(|s| crate::peer_label(&s.devices, &id))
                });
                let detail = match viewer {
                    Some(name) => format!("当前 {name} 正在观看本机屏幕"),
                    None => "允许同网已授权成员连接并查看本机画面。".to_owned(),
                };
                view()
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_t_color(p.border)
                    .child(text(detail).text_size(px(12.5)).text_color(p.text_2))
            })
            .into_element(),
        ),
        AclService::Clipboard => Some(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .min_h(px(56.0))
                .px(px(16.0))
                .py(px(8.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            text("同步剪贴板图片")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("关闭后仅同步纯文本内容")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || {
                    m3_switch(
                        Some(SharedString::from("同步剪贴板图片")),
                        move || subprefs.get().clipboard_allow_images,
                        paused.get(),
                        move |next| {
                            let mut prefs =
                                ui.state.with_untracked(Snapshot::effective_daily_subprefs);
                            prefs.clipboard_allow_images = next;
                            ui.send(Action::SetDailySubprefs(prefs));
                        },
                        p,
                    )
                }))
                .into_element(),
        ),
        AclService::Notifications => Some(
            view()
                .flex_col()
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .min_h(px(56.0))
                        .px(px(16.0))
                        .py(px(8.0))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    text("收到提醒时播放提示音")
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("接收跨设备通知提醒时触发系统提示音")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(m3_switch(
                            Some(SharedString::from("收到提醒时播放提示音")),
                            move || subprefs.get().notification_sound_enabled,
                            false,
                            move |next| {
                                let mut prefs =
                                    ui.state.with_untracked(Snapshot::effective_daily_subprefs);
                                prefs.notification_sound_enabled = next;
                                ui.send(Action::SetDailySubprefs(prefs));
                            },
                            p,
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .min_h(px(56.0))
                        .px(px(16.0))
                        .py(px(8.0))
                        .border_t_1()
                        .border_t_color(p.border)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    text("静音 30 分钟")
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text(move || {
                                        let _ = mute_tick.get();
                                        if ui.is_muted_now() {
                                            let mins = ui.muted_remaining_minutes();
                                            format!("静音中 · 剩余 {mins} 分钟")
                                        } else {
                                            "专注期间暂不弹出跨设备通知".to_owned()
                                        }
                                    })
                                    .tabular_nums()
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        )
                        .child(m3_switch(
                            Some(SharedString::from("静音 30 分钟")),
                            move || {
                                let _ = mute_tick.get();
                                ui.is_muted_now()
                            },
                            false,
                            move |_| ui.toggle_mute_30m(),
                            p,
                        )),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(8.0))
                        .px(px(16.0))
                        .py(px(10.0))
                        .border_t_1()
                        .border_t_color(p.border)
                        .child(
                            text("隐私预览")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        )
                        .child(dynamic(move || {
                            let cur = ui.notifications.preview.get();
                            let options = [
                                (Preview::Always, "始终显示"),
                                (Preview::WhenUnlocked, "解锁预览"),
                                (Preview::Never, "仅来源"),
                            ];
                            options.into_iter().fold(
                                view().flex_row().items_center().gap(px(8.0)).w_full(),
                                |row, (policy, label)| {
                                    let selected = cur == policy;
                                    row.child(
                                        button()
                                            .accessibility_label(Some(SharedString::from(label)))
                                            .flex_1()
                                            .min_h(px(48.0))
                                            .px(px(8.0))
                                            .items_center()
                                            .justify_center()
                                            .when(selected, |b| {
                                                b.rounded_full()
                                                    .bg(p.primary_container)
                                                    .border_1()
                                                    .border_color(p.accent)
                                            })
                                            .when(!selected, |b| {
                                                b.rounded(px(12.0))
                                                    .bg(p.bg_subtle)
                                                    .border_1()
                                                    .border_color(p.border)
                                            })
                                            .on_press(move || {
                                                ui.notifications.preview.set(policy);
                                                ui.refresh_notifications(None);
                                                if ui.preferences.with_untracked(Option::is_some) {
                                                    ui.save_preference(|prefs| {
                                                        prefs.notification_preview = policy;
                                                    });
                                                }
                                            })
                                            .child(
                                                text(label)
                                                    .text_size(px(12.5))
                                                    .font_weight(if selected {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(if selected {
                                                        p.on_primary_container
                                                    } else {
                                                        p.text_2
                                                    }),
                                            ),
                                    )
                                },
                            )
                        })),
                )
                .into_element(),
        ),
        AclService::Files => Some(
            dynamic(move || {
                let folder = ui
                    .snapshot_files_receive_folder()
                    .unwrap_or_else(|| "系统下载".to_owned());
                let active = ui.snapshot_files_active_count();
                let desc = if active > 0 {
                    format!("保存位置：{folder} · 当前 {active} 个文件传输中")
                } else {
                    format!("保存位置：{folder} · 收到文件时需本机确认后保存")
                };
                view()
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_t_color(p.border)
                    .child(
                        text(desc)
                            .tabular_nums()
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    )
            })
            .into_element(),
        ),
        _ => None,
    };

    let peer_rows = dynamic(move || {
        let svc_enabled = active_on.get();
        let peers = ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .map(|d| {
                    let nid = d.id.parse::<NodeId>().ok();
                    let allowed = android_peer_service_allowed(s, nid, service);
                    let name = crate::peer_label(&s.devices, &d.id);
                    (d.id.clone(), nid, name, allowed)
                })
                .collect::<Vec<_>>()
        });
        if peers.is_empty() {
            return view()
                .px(px(16.0))
                .py(px(10.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    text("当前网络暂无其他成员设备。")
                        .text_size(px(12.5))
                        .text_color(p.text_3),
                );
        }

        let mut list = view()
            .flex_col()
            .border_t_1()
            .border_t_color(p.border)
            .child(
                view().px(px(16.0)).pt(px(10.0)).pb(px(4.0)).child(
                    text("按设备放行")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                ),
            );

        for (peer_id, peer_node_id, peer_name, allowed) in peers {
            let toggle_peer = peer_id.clone();
            let can_toggle = svc_enabled && (peer_node_id.is_some() || service == AclService::Clipboard);
            let a11y = format!("允许 {peer_name} 访问本机能力");
            let badge = peer_health_badge(ui, &peer_id);
            let status_sub = if badge.tone == PeerHealthTone::Offline {
                "离线".to_owned()
            } else if badge.label.is_empty() {
                "在线".to_owned()
            } else {
                badge.label
            };
            list = list.child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .min_h(px(56.0))
                    .px(px(16.0))
                    .py(px(6.0))
                    .opacity(if svc_enabled { 1.0_f32 } else { 0.55_f32 })
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(peer_name)
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1)
                                    .truncate(),
                            )
                            .child(
                                text(status_sub)
                                    .tabular_nums()
                                    .text_size(px(12.0))
                                    .text_color(p.text_2)
                                    .truncate(),
                            ),
                    )
                    .child(m3_switch(
                        Some(SharedString::from(a11y)),
                        move || allowed,
                        !can_toggle,
                        move |next| {
                            dispatch_android_peer_acl(ui, &toggle_peer, peer_node_id, service, next);
                        },
                        p,
                    )),
            );
        }
        list
    });

    view()
        .flex_col()
        .bg(p.bg_subtle)
        .child(subpref_section)
        .child(peer_rows)
}

/// Android 16 Edge-to-Edge Day-0 onboarding shell (status/navigation safe-area insets +
/// clean brand header, zero bottom NavigationBar).
pub(crate) fn render_day0_shell(ui: Ui, body: AnyElement) -> AnyElement {
    let p = ui.palette();
    view()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .child(
            view()
                .flex_col()
                .flex_shrink_0()
                .pt_safe_area()
                .bg(p.bg_canvas)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .min_h(px(56.0))
                        .px(px(18.0))
                        .child(
                            view()
                                .size(px(34.0))
                                .rounded(px(11.0))
                                .bg(p.primary_container)
                                .items_center()
                                .justify_center()
                                .child(icon_view(UiIcon::Brand, 19.0, p.on_primary_container)),
                        )
                        .child(
                            text("MioCube")
                                .text_size(px(19.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                ),
        )
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .overflow_hidden()
                .child(body),
        )
        .child(view().flex_shrink_0().pb_safe_area())
        .into_element()
}

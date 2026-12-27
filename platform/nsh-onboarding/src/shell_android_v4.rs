//! Android 16 Material 3 Expressive native shell:
//! - `render_screen`: M3 TopAppBar (hidden on `Route::SettingsPage(_)`), global fault slot,
//!   active route content, Extended FAB on `Route::Devices`, persistent 68px M3 NavigationBar
//!   (3 -> 4 -> 5 dynamic tabs with 64x32 pill active indicator), and global overlay/toast layers.
//! - `render_local_host_page`: Android-only 4-item local capabilities list (desktop KVM
//!   excluded) with 2dp-gap M3 Expressive segmented cards and 52x32 M3 wide-track switches.

use std::rc::Rc;

use miocube_types::{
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
        peer_health_badge, render_global_fault_banner,
    },
    node::{Action, Snapshot},
    ui_icons::{UiIcon, icon_view},
    ui_kit::UiPalette,
};

/// Mobile-supported local host capabilities on Android (4 services; desktop KVM excluded).
pub(crate) const ANDROID_LOCAL_SERVICES: [AclService; 4] = [
    AclService::DesktopStream,
    AclService::Clipboard,
    AclService::Notifications,
    AclService::Files,
];

/// Android 16 Material 3 Expressive 2dp-gap segmented card shell:
/// first card: 22dp top / 4dp bottom; middle cards: 4dp; last card: 4dp top / 22dp bottom.
pub(crate) fn m3_expressive_card(index: usize, total: usize, p: UiPalette) -> View {
    let top_r = if index == 0 { 22.0 } else { 4.0 };
    let bot_r = if index + 1 >= total { 22.0 } else { 4.0 };
    view()
        .w_full()
        .rounded_t(px(top_r))
        .rounded_b(px(bot_r))
        .bg(p.bg_card)
        .overflow_hidden()
}

/// Material 3 `52x32` wide-track switch:
/// - ON: `p.accent` track, `24x24` `p.on_accent` thumb with centered `✓` check icon.
/// - OFF: `2px` `p.border_strong` outline track on `p.bg_hover` (`--sc-highest`), `16x16` `p.text_3` thumb.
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
                p.border_strong
            }
        })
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

    btn.child(dynamic(move || {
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
                .bg(p.text_3)
        }
    }))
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

    let main_stage = view()
        .relative()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .overflow_hidden()
        .child(dynamic(move || {
            render_global_fault_banner(ui, ui.skin(), p)
        }))
        .child(dynamic(move || {
            if ui.route.get() == Route::Devices {
                home_relay_status_strip(ui, p)
            } else {
                None
            }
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
        .into_element()
}

fn home_relay_status_strip(ui: Ui, p: UiPalette) -> Option<View> {
    let (paused, links_hit, non_own_peers) = ui.state.with(|s| {
        if s.network_paused {
            return (true, None, Vec::new());
        }
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        let links_hit = s.devices.iter().filter(|d| !d.own).find_map(|dev| {
            let facts = s.links.peer_path_facts(&dev.id);
            if facts.connected && facts.kind == Some(miocube_types::links::MemberPathKind::Relay) {
                let name = dev
                    .display_name
                    .clone()
                    .unwrap_or_else(|| crate::short_id(&dev.id).to_owned());
                Some((dev.id.clone(), name, facts.rtt_ms))
            } else {
                None
            }
        });
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        let links_hit: Option<(String, String, Option<u64>)> = None;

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
        (false, links_hit, peers)
    });

    if paused {
        return None;
    }

    let relay_peer = links_hit.or_else(|| {
        non_own_peers.into_iter().find_map(|(id, name)| {
            let badge = peer_health_badge(ui, &id);
            if badge.tone == PeerHealthTone::SlowRelay
                || badge.label.contains("中继")
                || badge.label.contains("中转")
            {
                Some((id, name, None))
            } else {
                None
            }
        })
    });

    let (peer_id, peer_name, rtt_ms) = relay_peer?;
    let status_text = match rtt_ms {
        Some(ms) => format!("{peer_name} · 中继 · {ms} ms ›"),
        None => format!("{peer_name} · 中继连接 ›"),
    };
    let reprobe_peer = peer_id.clone();

    Some(
        view()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .mx(px(16.0))
            .mt(px(4.0))
            .mb(px(2.0))
            .px(px(12.0))
            .py(px(7.0))
            .rounded(px(16.0))
            .bg(p.bg_subtle)
            .border_1()
            .border_color(p.border)
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("查看接入策略与中继状态")))
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .bg(Color::TRANSPARENT)
                    .active(|s| s.opacity(0.8))
                    .on_press(move || {
                        ui.navigate(Route::SettingsPage(SettingsSheetPage::Relay));
                    })
                    .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(p.amber))
                    .child(
                        text(status_text)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1)
                            .truncate()
                            .flex_1()
                            .min_w(px(0.0)),
                    ),
            )
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("重新探测直连")))
                    .flex_shrink_0()
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded_full()
                    .bg(p.bg_hover)
                    .hover(move |s| s.bg(p.accent_soft))
                    .active(|s| s.opacity(0.84))
                    .items_center()
                    .justify_center()
                    .on_press(move || {
                        ui.send(Action::ReprobeMemberDirect {
                            peer_id: reprobe_peer.clone(),
                        });
                    })
                    .child(
                        text("重测直连")
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.accent_ink),
                    ),
            ),
    )
}

fn top_app_bar(ui: Ui, p: UiPalette) -> View {
    let title = computed(move || match ui.route.get() {
        Route::LocalHost => "本机能力",
        Route::Dev => "远程开发",
        Route::Mesh => "虚拟私网",
        _ => "我的设备",
    });

    let status_pill_state = computed(move || {
        let summary = evaluate_topbar_health(ui);
        let (dot, bg, border, ink) = match summary.tone {
            DiagStepTone::Red => (p.red, p.red_soft, p.red_border, p.red_ink),
            DiagStepTone::Amber => (p.amber, p.bg_subtle, p.border, p.text_1),
            DiagStepTone::BlueInfo => (p.accent, p.accent_soft, p.accent_border, p.accent_ink),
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
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(36.0))
            .px(px(12.0))
            .rounded_full()
            .bg(bg)
            .border_1()
            .border_color(border)
            .hover(move |s| s.bg(p.bg_hover))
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
            .child(view().size(px(8.0)).flex_shrink_0().rounded_full().bg(dot_color))
            .child(
                text(label)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink),
            )
    });

    let notif_btn = button()
        .accessibility_label(Some(SharedString::from("跨设备通知")))
        .relative()
        .size(px(40.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(p.bg_subtle)
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(p.bg_hover))
        .active(|s| s.opacity(0.84))
        .on_press(move || {
            if ui.overlay.get_untracked() == Some(Overlay::Notifications) {
                ui.close_overlay();
            } else {
                ui.overlay.set(Some(Overlay::Notifications));
            }
        })
        .child(icon_view(UiIcon::Bell, 19.0, p.text_1))
        .child(when(
            move || unread_notifs.get() > 0,
            move || {
                view()
                    .absolute()
                    .top(px(4.0))
                    .right(px(4.0))
                    .min_w(px(16.0))
                    .h(px(16.0))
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
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.on_red),
                    )
            },
        ));

    view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .h(px(60.0))
        .px(px(16.0))
        .bg(p.bg_canvas)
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
                .gap(px(8.0))
                .child(status_pill)
                .child(notif_btn),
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
                .min_h(px(52.0))
                .px(px(18.0))
                .rounded(px(16.0))
                .bg(p.accent)
                .hover(move |s| s.bg(p.accent_hover))
                .active(|s| s.opacity(0.88))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .shadow([BoxShadow {
                    offset_y: px(6.0),
                    blur: px(16.0),
                    color: Color::rgba(0, 0, 0, 48),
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
                .child(
                    text("+")
                        .text_size(px(20.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.on_accent),
                )
                .child(
                    text(move || {
                        let n = requests.get();
                        if n > 0 {
                            format!("添加设备 ({n})")
                        } else {
                            "添加设备".to_owned()
                        }
                    })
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
            ("本机", UiIcon::Mobile, Route::LocalHost),
        ];
        if ui.dev_lens_enabled.get() {
            tabs.push(("开发", UiIcon::Terminal, Route::Dev));
        }
        if ui.mesh_lens_enabled.get() {
            tabs.push(("私网", UiIcon::Network, Route::Mesh));
        }
        tabs.push((
            "设置",
            UiIcon::Settings,
            Route::SettingsPage(SettingsSheetPage::Root),
        ));

        let mut bar = view()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .h(px(68.0))
            .px(px(6.0))
            .bg(p.bg_rail)
            .border_t_1()
            .border_t_color(p.border);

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
            bar = bar.child(
                button()
                    .accessibility_label(Some(SharedString::from(label)))
                    .selected(active)
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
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
                                        p.accent_soft
                                    } else {
                                        Color::TRANSPARENT
                                    })
                                    .child(icon_view(
                                        icon,
                                        20.0,
                                        if is_active { p.accent_ink } else { p.text_2 },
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

        bar
    })
    .into_element()
}

// ============================================================================
// Android `本机` Tab Page (`render_local_host_page`)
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

/// Android `本机` Tab page: renders ONLY the 4 mobile-supported local capabilities
/// (`DesktopStream`, `Clipboard`, `Notifications`, `Files`) in an Android 16 Material 3
/// Expressive 2dp-gap segmented card group with 52x32 M3 wide-track switches.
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
                                "已开启 {} / {} 项本机能力 · 点选项目可调整细项与设备白名单",
                                enabled_count.get(),
                                total
                            )
                        }
                    })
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
                            .py(px(12.0))
                            .rounded(px(20.0))
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(icon_view(UiIcon::Pause, 16.0, p.amber))
                                    .child(
                                        text("全部跨设备同步已暂停")
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1),
                                    ),
                            )
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("恢复同步")))
                                    .h(px(34.0))
                                    .px(px(14.0))
                                    .rounded_full()
                                    .bg(p.accent)
                                    .hover(move |s| s.bg(p.accent_hover))
                                    .on_press(move || ui.send(Action::ResumeNetwork))
                                    .child(
                                        text("恢复同步")
                                            .text_size(px(12.5))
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
    let (icon, title, overlay_target) = match service {
        AclService::DesktopStream => (UiIcon::Monitor, "远程桌面", Overlay::RemoteDesktopOpts),
        AclService::Clipboard => (UiIcon::Clipboard, "通用剪贴板", Overlay::ClipboardOpts),
        AclService::Notifications => (
            UiIcon::Bell,
            "跨设备通知",
            Overlay::NotifOpts(NotifSheetPage::Root),
        ),
        AclService::Files => (UiIcon::File, "接收文件", Overlay::FilesOpts),
        _ => (UiIcon::Activity, "本机能力", Overlay::RemoteDesktopOpts),
    };

    let row_state = computed(move || {
        let is_paused = paused.get();
        let fault = capability_fault_hint(ui, service);
        match service {
            AclService::DesktopStream => {
                let (supported, enabled, viewer, denied) = ui.state.with(|s| {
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
                    #[cfg(any(windows, test, not(feature = "host-runtime")))]
                    let enabled = acl_row
                        .map(|r| r.enabled)
                        .unwrap_or_else(|| s.desktop_stream.host_enabled_state());
                    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                    let enabled = acl_row.map(|r| r.enabled).unwrap_or(false);
                    #[cfg(any(windows, test, not(feature = "host-runtime")))]
                    let viewer = s
                        .desktop_stream
                        .host_active_viewer()
                        .map(|peer| crate::peer_label(&s.devices, peer));
                    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                    let viewer: Option<String> = None;
                    let denied = local_service_denied_count(s, AclService::DesktopStream);
                    (supported, enabled, viewer, denied)
                });
                let subtitle = if is_paused {
                    "已暂停".to_owned()
                } else if !supported {
                    "当前平台暂不支持".to_owned()
                } else if let Some(who) = viewer {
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
                    "已开启 · 点击管理授权设备".to_owned()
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
                let (supported, enabled, denied, folder) = ui.state.with(|s| {
                    let acl_row = s
                        .host_features
                        .as_ref()
                        .and_then(|f| f.local_acl.as_ref())
                        .and_then(|acl| {
                            acl.services.iter().find(|r| r.service == AclService::Files)
                        });
                    let supported = acl_row.map(|r| r.supported).unwrap_or(true);
                    let enabled = crate::daily_service_enabled_in(s, false, AclService::Files);
                    let denied = local_service_denied_count(s, AclService::Files);
                    #[cfg(all(
                        not(target_os = "android"),
                        not(target_arch = "wasm32"),
                        any(windows, test, not(feature = "host-runtime"))
                    ))]
                    let folder_label = match s.files.receive_folder_info() {
                        Some((true, path)) => {
                            let display = crate::shell_path(&path);
                            display
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .filter(|n| !n.trim().is_empty())
                                .unwrap_or_else(|| display.display().to_string())
                        }
                        _ => "下载".to_owned(),
                    };
                    #[cfg(not(all(
                        not(target_os = "android"),
                        not(target_arch = "wasm32"),
                        any(windows, test, not(feature = "host-runtime"))
                    )))]
                    let folder_label = "系统下载".to_owned();
                    (supported, enabled, denied, folder_label)
                });
                let subtitle = if is_paused {
                    "已暂停".to_owned()
                } else if !supported {
                    "当前平台暂不支持".to_owned()
                } else if !enabled {
                    "已关闭".to_owned()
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
    let target_open = overlay_target.clone();

    m3_expressive_card(index, total, p)
        .opacity(move || if paused.get() { 0.72_f32 } else { 1.0_f32 })
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .min_h(px(68.0))
                .pr(px(16.0))
                .gap(px(10.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from(format!("{title}选项"))))
                        .flex_row()
                        .items_center()
                        .gap(px(14.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .min_h(px(68.0))
                        .pl(px(16.0))
                        .pr(px(6.0))
                        .py(px(12.0))
                        .bg(Color::TRANSPARENT)
                        .hover(move |s| s.bg(p.bg_hover))
                        .active(|s| s.opacity(0.84))
                        .on_press(move || {
                            ui.overlay.set(Some(target_open.clone()));
                        })
                        .child(dynamic(move || {
                            let has_fault = row_state.with(|s| s.3.is_some());
                            let is_on = active_on.get();
                            let (bg, fg) = if has_fault {
                                (p.bg_hover, p.amber)
                            } else if is_on {
                                (p.accent_soft, p.accent_ink)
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
                    .gap(px(8.0))
                    .mx(px(12.0))
                    .mb(px(10.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .rounded(px(14.0))
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border)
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
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_2)
                                    .truncate()
                                    .flex_1()
                                    .min_w(px(0.0)),
                            )
                            .child(
                                text(fault.action_label)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent_ink)
                                    .flex_shrink_0(),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("不再提示此异常")))
                            .size(px(24.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(Color::TRANSPARENT)
                            .hover(move |s| s.bg(p.bg_hover))
                            .items_center()
                            .justify_center()
                            .on_press(move || ui.dismiss_capability_fault(fault_key.clone()))
                            .child(icon_view(UiIcon::Close, 12.0, p.text_2)),
                    )
            })
        }))
}

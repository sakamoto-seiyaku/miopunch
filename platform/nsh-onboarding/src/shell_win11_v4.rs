//! Windows 11 Fluent 2 native shell (NavigationView + Mica TitleBar + Inline SplitView host).

use std::rc::Rc;

use miocube_types::{
    NodeId,
    host_ipc::{AclService, LocalApiAccessTier},
    notifications::NotificationPreviewPolicy as Preview,
};
use nsh_base::button;
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, when},
    prelude::*,
};

use crate::{
    AddDeviceSheetPage, NotifSheetPage, Overlay, Route, SettingsSheetPage, Ui,
    diag_slots::{
        DiagStepTone, capability_fault_hint, evaluate_topbar_health, render_global_fault_banner,
    },
    node::{Action, Snapshot},
    ui_icons::{UiIcon, icon_view},
    ui_kit::UiPalette,
};

/// Fluent 2 ToggleSwitch (40x20 outlined capsule with optional leading `开` / `关` label).
pub(crate) fn fluent_toggle_switch(
    label: Option<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    show_label: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    let checked = Rc::new(checked);
    let checked_text = checked.clone();
    let checked_track_bg = checked.clone();
    let checked_track_border = checked.clone();
    let checked_knob_bg = checked.clone();
    let checked_knob_ml = checked.clone();
    let checked_press = checked.clone();

    let mut btn = button()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(8.0))
        .bg(Color::TRANSPARENT)
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.45))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            if !disabled {
                on_toggle(!checked_press());
            }
        });

    if let Some(a11y) = label {
        btn = btn.accessibility_label(Some(a11y));
    }

    if show_label {
        btn = btn.child(
            text(move || if checked_text() { "开" } else { "关" })
                .w(px(16.0))
                .text_right()
                .text_size(px(12.5))
                .font_weight(FontWeight::NORMAL)
                .text_color(p.text_1),
        );
    }

    btn.child(
        view()
            .w(px(40.0))
            .h(px(20.0))
            .px(px(3.0))
            .rounded_full()
            .border_1()
            .flex_row()
            .items_center()
            .bg(move || {
                if checked_track_bg() {
                    p.accent
                } else {
                    Color::TRANSPARENT
                }
            })
            .border_color(move || {
                if checked_track_border() {
                    p.accent
                } else {
                    p.border_strong
                }
            })
            .child(
                view()
                    .size(px(12.0))
                    .rounded_full()
                    .bg(move || {
                        if checked_knob_bg() {
                            p.on_accent
                        } else {
                            p.text_2
                        }
                    })
                    .ml(move || px(if checked_knob_ml() { 20.0 } else { 0.0 })),
            ),
    )
    .into_element()
}

pub(crate) fn fluent_secondary_button(
    label: impl Into<String>,
    compact: bool,
    enabled: bool,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let label = SharedString::from(label.into());
    button()
        .accessibility_label(Some(label.clone()))
        .disabled(!enabled)
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(px(if compact { 26.0 } else { 30.0 }))
        .px(px(if compact { 9.0 } else { 12.0 }))
        .rounded(px(4.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border_strong)
        .hover(move |s| s.bg(p.bg_hover))
        .active(|s| s.opacity(0.85))
        .disabled_style(|s| s.opacity(0.45))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(if compact { 12.0 } else { 12.5 }))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_1),
        )
        .into_element()
}

fn trigger_add_device(ui: Ui) {
    ui.overlay
        .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)));
    let can_invite = ui.state.with_untracked(|s| {
        s.administrator
            && !matches!(s.service_access_tier, Some(LocalApiAccessTier::ReadOnly))
    });
    if can_invite {
        ui.send(Action::Invite);
    }
}

fn shell_chrome_bg(p: UiPalette) -> Color {
    #[cfg(windows)]
    {
        let _ = p;
        Color::TRANSPARENT
    }
    #[cfg(not(windows))]
    {
        p.bg_rail
    }
}

pub(crate) fn render_screen(ui: Ui, p: UiPalette) -> AnyElement {
    // Auto-collapse inspector silently if the selected peer leaves the member list.
    effect(move || {
        if let Some(peer_id) = ui.selected_inspector_peer.get() {
            let exists = ui
                .state
                .with(|s| s.devices.iter().any(|d| !d.own && d.id == peer_id));
            if !exists {
                ui.inspector_inbound_subpage.set(false);
                ui.selected_inspector_peer.set(None);
            }
        }
    });

    let active_inspector_peer = computed(move || {
        if ui.route.get() != Route::Devices {
            return None;
        }
        let peer_id = ui.selected_inspector_peer.get()?;
        let exists = ui
            .state
            .with(|s| s.devices.iter().any(|d| !d.own && d.id == peer_id));
        exists.then_some(peer_id)
    });

    let main_stage = view()
        .flex_row()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .rounded_tl(px(8.0))
        .border_t_1()
        .border_l_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .overflow_hidden()
                .child(dynamic(move || render_global_fault_banner(ui, ui.skin(), p)))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .child(dynamic(move || ui.route_page(ui.route.get(), p))),
                ),
        )
        .child(dynamic(move || {
            active_inspector_peer.get().map(|peer_id| {
                view()
                    .flex_col()
                    .flex_shrink_0()
                    .w(px(336.0))
                    .min_h(px(0.0))
                    .bg(Color::TRANSPARENT)
                    .border_l_1()
                    .border_color(p.border)
                    .overflow_hidden()
                    .child(crate::inspector_win11_v4::render_inspector(ui, peer_id, p))
            })
        }));

    let body = view()
        .flex_row()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .child(render_nav_rail(ui, p))
        .child(main_stage);

    view()
        .relative()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .bg(shell_chrome_bg(p))
        .child(render_titlebar(ui, p))
        .child(body)
        .child(when(
            move || ui.developer_debug.get(),
            move || crate::diagnostics::strip(ui),
        ))
        .child(crate::shell_overlays_v4::render_live_pill(ui, p))
        .child(ui.floating_toast(p))
        .child(ui.global_privacy_layer(p))
        .child(dynamic(move || {
            ui.overlay.get().map(|ov| ui.overlay_view(ov, p))
        }))
        .into_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TitleStatusKind {
    Green,
    BlueInfo,
    Amber,
    Red,
    Muted,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Controlling,
}

fn render_titlebar(ui: Ui, p: UiPalette) -> View {
    let requests = computed(move || ui.state.with(|s| s.requests.len()));
    let unread_notifs = computed(move || ui.notification_badge_count());

    let status_info = computed(move || {
        let summary = evaluate_topbar_health(ui);
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        if !summary.has_blocking_fault {
            let controlling = ui.state.with(|s| {
                if s.network_paused {
                    return None;
                }
                s.desktop_input
                    .status()
                    .controlling
                    .map(|target| crate::peer_label(&s.devices, &target.to_string()))
            });
            if let Some(name) = controlling {
                return (
                    format!("正在跨屏 · {name}"),
                    TitleStatusKind::Controlling,
                    false,
                );
            }
        }
        let kind = match summary.tone {
            DiagStepTone::Green => TitleStatusKind::Green,
            DiagStepTone::BlueInfo => TitleStatusKind::BlueInfo,
            DiagStepTone::Amber => TitleStatusKind::Amber,
            DiagStepTone::Red => TitleStatusKind::Red,
            DiagStepTone::Muted => TitleStatusKind::Muted,
        };
        (summary.pill_label, kind, summary.has_blocking_fault)
    });

    let status_slot = dynamic(move || {
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        {
            let active_stream_viewer = ui.state.with(|s| {
                s.desktop_stream
                    .host_active_viewer()
                    .map(|peer| crate::peer_label(&s.devices, peer))
            });
            if let Some(peer_name) = active_stream_viewer {
                return view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(4.0))
                    .bg(p.red_soft)
                    .border_1()
                    .border_color(p.red_border)
                    .child(view().size(px(6.0)).rounded_full().bg(p.red))
                    .child(
                        text(format!("{peer_name} 正在查看屏幕"))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.red_ink),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("断开远端桌面观看")))
                            .h(px(18.0))
                            .px(px(6.0))
                            .rounded(px(3.0))
                            .bg(p.red)
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                ui.send(Action::DesktopStream(
                                    crate::desktop_stream::Action::DisconnectViewer,
                                ));
                                ui.show_toast("已断开远端桌面观看会话".into());
                            })
                            .child(
                                text("断开")
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.on_red),
                            ),
                    )
                    .into_element();
            }
        }

        let (label, kind, is_fault) = status_info.get();
        let (dot, bg, border, ink) = match kind {
            TitleStatusKind::Red => (p.red, p.red_soft, p.red_border, p.red_ink),
            TitleStatusKind::Amber => (p.amber, p.bg_card, p.border, p.text_1),
            TitleStatusKind::BlueInfo => (p.accent, p.bg_card, p.border, p.text_1),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            TitleStatusKind::Controlling => (p.accent, p.bg_card, p.border, p.text_1),
            TitleStatusKind::Green => (p.green, p.bg_card, p.border, p.text_2),
            TitleStatusKind::Muted => (p.dot_offline, p.bg_card, p.border, p.text_2),
        };

        button()
            .accessibility_label(Some(SharedString::from("状态与快捷控制")))
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(px(4.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .hover(move |s| s.bg(p.bg_hover))
            .on_press(move || {
                if is_fault {
                    ui.open_diag(None);
                } else if ui.overlay.get_untracked() == Some(Overlay::StatusPopover) {
                    ui.overlay.set(None);
                } else {
                    ui.overlay.set(Some(Overlay::StatusPopover));
                }
            })
            .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(dot))
            .child(
                text(label)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink),
            )
            .into_element()
    });

    let add_btn = button()
        .accessibility_label(Some(SharedString::from("添加设备")))
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(4.0))
        .h(px(26.0))
        .px(px(10.0))
        .rounded(px(4.0))
        .bg(p.accent_soft)
        .border_1()
        .border_color(p.accent_border)
        .hover(move |s| s.bg(p.bg_hover))
        .on_press(move || trigger_add_device(ui))
        .child(
            text(move || {
                let n = requests.get();
                if n > 0 {
                    format!("+ 添加设备 ({n})")
                } else {
                    "+ 添加设备".to_owned()
                }
            })
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.accent_ink),
        );

    let notif_btn = button()
        .accessibility_label(Some(SharedString::from("通知中心")))
        .relative()
        .flex_shrink_0()
        .size(px(26.0))
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .bg(Color::TRANSPARENT)
        .hover(move |s| s.bg(p.bg_hover))
        .on_press(move || ui.overlay.set(Some(Overlay::Notifications)))
        .child(icon_view(UiIcon::Bell, 14.0, p.text_2))
        .child(when(
            move || unread_notifs.get() > 0,
            move || {
                view()
                    .absolute()
                    .top(px(2.0))
                    .right(px(2.0))
                    .size(px(7.0))
                    .rounded_full()
                    .bg(p.red)
            },
        ));

    view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .h(px(38.0))
        .pl(px(14.0))
        .bg(Color::TRANSPARENT)
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.0))
                .child(
                    view()
                        .size(px(18.0))
                        .flex_shrink_0()
                        .rounded(px(4.0))
                        .bg(p.accent_soft)
                        .border_1()
                        .border_color(p.accent_border)
                        .items_center()
                        .justify_center()
                        .child(icon_view(UiIcon::Devices, 11.0, p.accent)),
                )
                .child(
                    text("MioCube")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(status_slot),
        )
        .child(
            view()
                .flex_1()
                .h_full()
                .min_w(px(20.0))
                .window_drag(true),
        )
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .child(add_btn)
                .child(notif_btn)
                // Reserve 140px safe zone for native Windows Caption Controls (Min/Max/Close).
                .child(view().w(px(140.0)).h_full().flex_shrink_0()),
        )
}

fn render_nav_rail(ui: Ui, p: UiPalette) -> View {
    let show_advanced =
        computed(move || ui.dev_lens_enabled.get() || ui.mesh_lens_enabled.get());

    let devices_sel = computed(move || ui.route.with(Route::root) == Route::Devices);
    let local_sel = computed(move || ui.route.with(Route::root) == Route::LocalHost);
    let dev_sel = computed(move || ui.route.with(Route::root) == Route::Dev);
    let mesh_sel = computed(move || ui.route.with(Route::root) == Route::Mesh);
    let settings_sel = computed(move || {
        matches!(
            ui.route.with(Route::root),
            Route::SettingsPage(_) | Route::Settings
        )
    });

    view()
        .flex_col()
        .flex_shrink_0()
        .items_center()
        .w(px(48.0))
        .min_h(px(0.0))
        .px(px(4.0))
        .pt(px(4.0))
        .pb(px(8.0))
        .gap(px(4.0))
        .bg(Color::TRANSPARENT)
        .child(nav_item(
            ui,
            "我的设备",
            UiIcon::Devices,
            Route::Devices,
            devices_sel,
            p,
        ))
        .child(nav_item(
            ui,
            "本机协作",
            UiIcon::CrossScreen,
            Route::LocalHost,
            local_sel,
            p,
        ))
        .child(when(
            move || show_advanced.get(),
            move || {
                view()
                    .flex_col()
                    .items_center()
                    .gap(px(4.0))
                    .child(view().w(px(24.0)).h(px(1.0)).my(px(4.0)).bg(p.border))
                    .child(when(
                        move || ui.dev_lens_enabled.get(),
                        move || {
                            nav_item(ui, "远程开发", UiIcon::Terminal, Route::Dev, dev_sel, p)
                        },
                    ))
                    .child(when(
                        move || ui.mesh_lens_enabled.get(),
                        move || {
                            nav_item(ui, "虚拟私网", UiIcon::Network, Route::Mesh, mesh_sel, p)
                        },
                    ))
            },
        ))
        .child(view().flex_1())
        .child(view().w(px(24.0)).h(px(1.0)).my(px(4.0)).bg(p.border))
        .child(nav_item(
            ui,
            "设置",
            UiIcon::Settings,
            Route::SettingsPage(SettingsSheetPage::Root),
            settings_sel,
            p,
        ))
}

fn nav_item(
    ui: Ui,
    full_label: &'static str,
    icon: UiIcon,
    target: Route,
    selected: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    dynamic(move || {
        let is_selected = selected.get();
        let dest = target.clone();
        let icon_color = if is_selected { p.text_1 } else { p.text_2 };

        let mut btn = button()
            .accessibility_label(Some(SharedString::from(full_label)))
            .selected(is_selected)
            .relative()
            .flex_row()
            .items_center()
            .justify_center()
            .w(px(40.0))
            .h(px(36.0))
            .flex_shrink_0()
            .rounded(px(4.0))
            .bg(if is_selected {
                p.bg_hover
            } else {
                Color::TRANSPARENT
            })
            .hover(move |s| s.bg(p.bg_hover))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
            .on_press(move || ui.navigate(dest.clone()))
            .child(icon_view(icon, 17.0, icon_color));

        if is_selected {
            btn = btn.child(
                view()
                    .absolute()
                    .left(px(0.0))
                    .top(px(10.0))
                    .w(px(3.0))
                    .h(px(16.0))
                    .rounded_full()
                    .bg(p.accent),
            );
        }

        btn.into_element()
    })
    .into_element()
}

// ============================================================================
// Windows 11 Full-Page `本机协作` (`Route::LocalHost`)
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

pub(crate) fn render_local_host_page(ui: Ui, p: UiPalette) -> AnyElement {
    let paused = computed(move || ui.state.with(|s| s.network_paused));
    let expanded_service = signal(None::<AclService>);

    let mute_tick = signal(0u64);
    nsh_core::element::set_interval(std::time::Duration::from_secs(30), move || {
        mute_tick.update(|n| *n = n.wrapping_add(1));
    });

    let header = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            view()
                .flex_col()
                .gap(px(4.0))
                .flex_1()
                .min_w(px(200.0))
                .child(
                    text("本机协作")
                        .text_size(px(26.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    text("控制其他设备访问本机的能力，与单机设备设置实时同步。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                ),
        )
        .child(fluent_secondary_button("自定义卡片", false, true, p, move || {
            ui.overlay.set(Some(Overlay::DailyCardsCustomize));
        }));

    let paused_banner = when(paused, move || {
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(10.0))
            .rounded(px(8.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border_strong)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon_view(UiIcon::Pause, 15.0, p.amber))
                    .child(
                        text("同步已暂停 · 恢复同步后可切换并启用本机协作能力")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    ),
            )
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("恢复同步")))
                    .h(px(28.0))
                    .px(px(11.0))
                    .rounded(px(4.0))
                    .bg(p.accent)
                    .hover(move |s| s.bg(p.accent_hover))
                    .items_center()
                    .justify_center()
                    .on_press(move || ui.send(Action::ResumeNetwork))
                    .child(
                        text("恢复同步")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.on_accent),
                    ),
            )
    });

    let cards = view()
        .flex_col()
        .gap(px(4.0))
        .child(render_kvm_card(ui, paused, expanded_service, p))
        .child(render_remote_desktop_card(ui, paused, expanded_service, p))
        .child(render_clipboard_card(ui, paused, expanded_service, p))
        .child(render_notifications_card(
            ui,
            paused,
            mute_tick,
            expanded_service,
            p,
        ))
        .child(render_files_card(ui, paused, expanded_service, p));

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .bg(Color::TRANSPARENT)
        .child(
            view().w_full().items_center().child(
                view()
                    .flex_col()
                    .w_full()
                    .max_w(px(980.0))
                    .px(px(28.0))
                    .pt(px(22.0))
                    .pb(px(96.0))
                    .gap(px(16.0))
                    .child(header)
                    .child(paused_banner)
                    .child(cards),
            ),
        )
        .into_element()
}

/// WCT SettingsExpander child toggle row aligned to 1px vertical precision with parent ToggleSwitch:
/// parent right offset = 16px pad + 20px chevron + 14px gap = 50px;
/// parent text left offset = 16px pad + 18px icon + 14px gap = 48px.
fn expander_toggle_row(
    title: &'static str,
    subtitle: Option<&'static str>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> View {
    let mut info = view()
        .flex_col()
        .gap(px(2.0))
        .flex_1()
        .min_w(px(0.0))
        .child(
            text(title)
                .text_size(px(13.5))
                .font_weight(FontWeight::NORMAL)
                .text_color(p.text_1)
                .truncate(),
        );
    if let Some(desc) = subtitle {
        info = info.child(
            text(desc)
                .text_size(px(12.0))
                .text_color(p.text_2)
                .truncate(),
        );
    }

    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .min_h(px(48.0))
        .pl(px(48.0))
        .pr(px(50.0))
        .py(px(8.0))
        .border_t_1()
        .border_t_color(p.border)
        .child(info)
        .child(fluent_toggle_switch(
            Some(SharedString::from(title)),
            checked,
            disabled,
            true,
            on_toggle,
            p,
        ))
}

fn expander_peer_rows(ui: Ui, service: AclService, service_enabled: bool, p: UiPalette) -> AnyElement {
    let peers = ui.state.with(|s| {
        s.devices
            .iter()
            .filter(|d| !d.own)
            .map(|d| {
                let nid = d.id.parse::<NodeId>().ok();
                let (supported, local_enabled, allowed) =
                    crate::inspector_win11_v4::inbound_service_state(s, &d.id, nid, service);
                let (conn_label, online, _) = crate::devices_v3::device_connection(s, d);
                (
                    d.id.clone(),
                    nid,
                    crate::peer_label(&s.devices, &d.id),
                    if online { conn_label } else { "离线".to_owned() },
                    supported && local_enabled && service_enabled,
                    allowed,
                )
            })
            .collect::<Vec<_>>()
    });

    if peers.is_empty() {
        return view().into_element();
    }

    let mut container = view().flex_col().child(
        view()
            .pl(px(48.0))
            .pr(px(50.0))
            .pt(px(8.0))
            .pb(px(4.0))
            .border_t_1()
            .border_t_color(p.border)
            .child(
                text("按设备放行")
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_3),
            ),
    );

    for (peer_id, peer_node_id, peer_name, status_label, can_edit, allowed) in peers {
        let toggle_peer = peer_id.clone();
        let toggle_a11y = format!("允许 {peer_name} 使用此能力");
        let disabled = !can_edit
            || (matches!(
                service,
                AclService::DesktopStream | AclService::Notifications | AclService::Files
            ) && peer_node_id.is_none());
        container = container.child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(14.0))
                .min_h(px(48.0))
                .pl(px(48.0))
                .pr(px(50.0))
                .py(px(8.0))
                .border_t_1()
                .border_t_color(p.border)
                .opacity(if service_enabled { 1.0_f32 } else { 0.5_f32 })
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text(peer_name)
                                .text_size(px(13.5))
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(
                            text(status_label)
                                .text_size(px(12.0))
                                .text_color(p.text_2)
                                .truncate(),
                        ),
                )
                .child(fluent_toggle_switch(
                    Some(SharedString::from(toggle_a11y)),
                    move || allowed,
                    disabled,
                    true,
                    move |next| {
                        crate::inspector_win11_v4::dispatch_peer_acl(
                            ui,
                            &toggle_peer,
                            peer_node_id,
                            service,
                            next,
                        );
                    },
                    p,
                )),
        );
    }

    container.into_element()
}

#[allow(clippy::too_many_arguments)]
fn settings_expander_card(
    ui: Ui,
    service: AclService,
    icon: UiIcon,
    title: &'static str,
    subtitle: impl Fn() -> String + 'static,
    active_on: Memo<bool>,
    disabled: Memo<bool>,
    expanded_service: Signal<Option<AclService>>,
    extra_subpref: Option<(&'static str, &'static str)>,
    options_button_label: &'static str,
    on_options: impl Fn() + 'static,
    p: UiPalette,
) -> View {
    let toggle_label = SharedString::from(format!("开关{title}"));
    let expand_label = SharedString::from(format!("展开{title}选项"));
    let is_expanded = computed(move || expanded_service.get() == Some(service));
    let on_options = Rc::new(on_options);

    let parent_row = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .min_h(px(62.0))
        .px(px(16.0))
        .py(px(12.0))
        .child(
            button()
                .accessibility_label(Some(expand_label.clone()))
                .flex_row()
                .items_center()
                .gap(px(14.0))
                .flex_1()
                .min_w(px(0.0))
                .bg(Color::TRANSPARENT)
                .on_press(move || {
                    expanded_service.update(|cur| {
                        *cur = if *cur == Some(service) {
                            None
                        } else {
                            Some(service)
                        };
                    });
                })
                .child(dynamic(move || {
                    let on = active_on.get();
                    view()
                        .w(px(18.0))
                        .h(px(18.0))
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .child(icon_view(icon, 17.0, if on { p.text_1 } else { p.text_2 }))
                }))
                .child(
                    view()
                        .flex_col()
                        .items_start()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text(title)
                                .text_size(px(14.0))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(
                            text(subtitle)
                                .text_size(px(12.0))
                                .text_color(p.text_2)
                                .truncate(),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(14.0))
                .child(dynamic(move || {
                    let is_disabled = disabled.get();
                    fluent_toggle_switch(
                        Some(toggle_label.clone()),
                        move || active_on.get(),
                        is_disabled,
                        true,
                        move |next| ui.set_daily_service_enabled(service, next),
                        p,
                    )
                }))
                .child(
                    button()
                        .accessibility_label(Some(expand_label))
                        .size(px(20.0))
                        .flex_shrink_0()
                        .rounded(px(4.0))
                        .bg(Color::TRANSPARENT)
                        .hover(move |s| s.bg(p.bg_hover))
                        .items_center()
                        .justify_center()
                        .on_press(move || {
                            expanded_service.update(|cur| {
                                *cur = if *cur == Some(service) {
                                    None
                                } else {
                                    Some(service)
                                };
                            });
                        })
                        .child(
                            text(move || if is_expanded.get() { "▴" } else { "▾" })
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                ),
        );

    let expanded_body = when(is_expanded, move || {
        let on_opts = on_options.clone();
        let subpref_row = extra_subpref.map(|(sub_title, sub_desc)| {
            dynamic(move || {
                let is_disabled = disabled.get();
                let subpref_checked = move || {
                    let prefs = ui.state.with(Snapshot::effective_daily_subprefs);
                    match service {
                        AclService::Clipboard => prefs.clipboard_allow_images,
                        AclService::Notifications => prefs.notification_sound_enabled,
                        AclService::DesktopInput => prefs.desktop_input_sync_lock_screen,
                        _ => false,
                    }
                };
                expander_toggle_row(
                    sub_title,
                    Some(sub_desc),
                    subpref_checked,
                    is_disabled,
                    move |next| {
                        let mut prefs = ui.state.with_untracked(Snapshot::effective_daily_subprefs);
                        match service {
                            AclService::Clipboard => prefs.clipboard_allow_images = next,
                            AclService::Notifications => prefs.notification_sound_enabled = next,
                            AclService::DesktopInput => {
                                prefs.desktop_input_sync_lock_screen = next
                            }
                            _ => return,
                        }
                        ui.send(Action::SetDailySubprefs(prefs));
                    },
                    p,
                )
            })
        });

        let options_row = view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(14.0))
            .min_h(px(46.0))
            .pl(px(48.0))
            .pr(px(16.0))
            .py(px(8.0))
            .border_t_1()
            .border_t_color(p.border)
            .child(
                text(options_button_label)
                    .text_size(px(13.0))
                    .text_color(p.text_2),
            )
            .child(fluent_secondary_button("选项", true, true, p, move || {
                on_opts();
            }));

        view()
            .flex_col()
            .bg(p.bg_subtle)
            .child(subpref_row)
            .child(dynamic(move || {
                expander_peer_rows(ui, service, active_on.get(), p)
            }))
            .child(options_row)
    });

    let fault_strip = dynamic(move || {
        capability_fault_hint(ui, service).map(|fault| {
            let fault_key = fault.fault_key;
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pl(px(48.0))
                .pr(px(16.0))
                .py(px(7.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(icon_view(UiIcon::Warning, 12.0, p.amber_ink))
                        .child(
                            text(fault.summary)
                                .text_size(px(11.5))
                                .text_color(p.amber_ink)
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
                            button()
                                .accessibility_label(Some(SharedString::from(fault.action_label)))
                                .flex_shrink_0()
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(p.bg_subtle)
                                .border_1()
                                .border_color(p.border)
                                .hover(move |s| s.bg(p.bg_hover))
                                .on_press(move || match service {
                                    AclService::Files => ui.overlay.set(Some(Overlay::FilesOpts)),
                                    AclService::Notifications => ui
                                        .overlay
                                        .set(Some(Overlay::NotifOpts(NotifSheetPage::Root))),
                                    _ => ui.open_diag(None),
                                })
                                .child(
                                    text(fault.action_label)
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.amber_ink),
                                ),
                        )
                        .child(
                            button()
                                .accessibility_label(Some(SharedString::from("不再提示此异常")))
                                .size(px(20.0))
                                .flex_shrink_0()
                                .rounded(px(4.0))
                                .bg(Color::TRANSPARENT)
                                .hover(move |s| s.bg(p.bg_hover))
                                .items_center()
                                .justify_center()
                                .on_press(move || {
                                    ui.dismiss_capability_fault(fault_key.clone());
                                })
                                .child(icon_view(UiIcon::Close, 10.5, p.text_2)),
                        ),
                )
        })
    });

    view()
        .flex_col()
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(parent_row)
        .child(fault_strip)
        .child(expanded_body)
}

fn render_kvm_card(
    ui: Ui,
    paused: Memo<bool>,
    expanded_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> View {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    let kvm = computed(move || {
        ui.state.with(|s| {
            let st = s.desktop_input.status();
            let denied = local_service_denied_count(s, AclService::DesktopInput);
            (
                st.capable,
                st.enabled,
                st.controlling.map(|k| k.to_string()),
                st.controlled_by.map(|k| k.to_string()),
                st.arrangement
                    .as_ref()
                    .map(|a| a.placements().len())
                    .unwrap_or(0),
                denied,
            )
        })
    });
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    let kvm = computed(move || {
        ui.state.with(|s| {
            let row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| {
                    acl.services
                        .iter()
                        .find(|r| r.service == AclService::DesktopInput)
                });
            let capable = row.map(|r| r.supported).unwrap_or(false);
            let enabled = row.map(|r| r.enabled).unwrap_or(false);
            let denied = local_service_denied_count(s, AclService::DesktopInput);
            (capable, enabled, None::<String>, None::<String>, 0usize, denied)
        })
    });

    let active_on = computed(move || !paused.get() && kvm.with(|v| v.1));
    let disabled = computed(move || paused.get() || !kvm.with(|v| v.0));

    settings_expander_card(
        ui,
        AclService::DesktopInput,
        UiIcon::CrossScreen,
        "共享键鼠",
        move || {
            if paused.get() {
                return "已暂停".to_owned();
            }
            let (capable, enabled, controlling, controlled_by, docked, denied) = kvm.get();
            if !capable {
                "当前平台暂不支持".to_owned()
            } else if let Some(peer) = controlled_by {
                let name = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &peer));
                format!("正被 {name} 控制")
            } else if let Some(peer) = controlling {
                let name = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &peer));
                format!("光标在 {name}")
            } else if !enabled {
                "已关闭".to_owned()
            } else if docked > 0 && denied > 0 {
                format!("已排齐 {docked} 台 · 排除 {denied} 台")
            } else if docked > 0 {
                format!("已排齐 {docked} 台 · 滑边跨屏")
            } else if denied > 0 {
                format!("同网互通 · 已排除 {denied} 台")
            } else {
                "已开启 · 展开可编排屏幕与锁屏联动".to_owned()
            }
        },
        active_on,
        disabled,
        expanded_service,
        Some((
            "锁屏时同步锁定其他设备",
            "本机锁定时同步锁定参与跨屏键鼠的其他设备",
        )),
        "屏幕布局与热区编排",
        move || ui.overlay.set(Some(Overlay::DeskMat)),
        p,
    )
}

fn render_remote_desktop_card(
    ui: Ui,
    paused: Memo<bool>,
    expanded_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> View {
    let stream_info = computed(move || {
        ui.state.with(|s| {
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
        })
    });

    let active_on = computed(move || !paused.get() && stream_info.with(|v| v.1));
    let disabled = computed(move || paused.get() || !stream_info.with(|v| v.0));

    settings_expander_card(
        ui,
        AclService::DesktopStream,
        UiIcon::Monitor,
        "远程桌面",
        move || {
            if paused.get() {
                return "已暂停".to_owned();
            }
            let (supported, enabled, viewer, denied) = stream_info.get();
            if !supported {
                "当前平台暂不支持".to_owned()
            } else if let Some(who) = viewer {
                format!("{who} 正在观看")
            } else if !enabled {
                "已关闭".to_owned()
            } else if denied > 0 {
                format!("同网可连 · 已排除 {denied} 台")
            } else {
                "已开启 · 同网成员可连".to_owned()
            }
        },
        active_on,
        disabled,
        expanded_service,
        None,
        "被控声音与桌面串流选项",
        move || ui.overlay.set(Some(Overlay::RemoteDesktopOpts)),
        p,
    )
}

fn render_clipboard_card(
    ui: Ui,
    paused: Memo<bool>,
    expanded_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> View {
    let clip = computed(move || {
        ui.state.with(|s| {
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
        })
    });

    let active_on = computed(move || !paused.get() && clip.with(|v| v.1));
    let disabled = computed(move || paused.get() || !clip.with(|v| v.0));

    settings_expander_card(
        ui,
        AclService::Clipboard,
        UiIcon::Clipboard,
        "通用剪贴板",
        move || {
            if paused.get() {
                return "已暂停".to_owned();
            }
            let (present, enabled, allowed, default_allow, denied) = clip.get();
            if !present {
                "暂不可用".to_owned()
            } else if !enabled {
                "已关闭".to_owned()
            } else if denied > 0 {
                format!("同网互通 · 已排除 {denied} 台")
            } else if default_allow || allowed > 0 {
                "文本、图片与文件接力".to_owned()
            } else {
                "已开启 · 展开管理设备放行".to_owned()
            }
        },
        active_on,
        disabled,
        expanded_service,
        Some((
            "同步剪贴板图片",
            "复制截图与图片时同步传输到信任设备",
        )),
        "剪贴板高级选项",
        move || ui.overlay.set(Some(Overlay::ClipboardOpts)),
        p,
    )
}

fn render_notifications_card(
    ui: Ui,
    paused: Memo<bool>,
    mute_tick: Signal<u64>,
    expanded_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> View {
    let active = computed(move || ui.state.with(crate::notifications_v3::active));
    let notif_configured = computed(move || ui.daily_service_enabled(AclService::Notifications));
    let active_on = computed(move || !paused.get() && active.get() && notif_configured.get());
    let disabled = computed(move || paused.get() || !active.get());
    let unread = computed(move || ui.notification_badge_count());
    let denied_cnt = computed(move || {
        ui.state
            .with(|s| local_service_denied_count(s, AclService::Notifications))
    });

    settings_expander_card(
        ui,
        AclService::Notifications,
        UiIcon::Bell,
        "跨设备通知",
        move || {
            if paused.get() {
                return "已暂停".to_owned();
            }
            if !active.get() {
                return "待联机 · 上线后就绪".to_owned();
            }
            if !notif_configured.get() {
                return "已关闭".to_owned();
            }
            let _ = mute_tick.get();
            if ui.is_muted_now() {
                let mins = ui.muted_remaining_minutes();
                return format!("静音 · 剩 {mins} 分钟");
            }
            let preview = preview_policy_label(ui.notifications.preview.get());
            let count = unread.get();
            let denied = denied_cnt.get();
            if count > 0 {
                format!("{count} 条待处理 · {preview}")
            } else if denied > 0 {
                format!("{preview} · 排除 {denied} 台")
            } else {
                preview.to_owned()
            }
        },
        active_on,
        disabled,
        expanded_service,
        Some((
            "收到提醒时播放提示音",
            "有来自其他设备的新通知时在本机播放提示音",
        )),
        "预览策略、静音与历史通知",
        move || {
            ui.overlay
                .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
        },
        p,
    )
}

fn render_files_card(
    ui: Ui,
    paused: Memo<bool>,
    expanded_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> View {
    let files_info = computed(move || {
        ui.state.with(|s| {
            let acl_row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| acl.services.iter().find(|r| r.service == AclService::Files));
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
            let folder_label = "下载".to_owned();
            (supported, enabled, denied, folder_label)
        })
    });

    let active_on = computed(move || !paused.get() && files_info.with(|v| v.1));
    let disabled = computed(move || paused.get() || !files_info.with(|v| v.0));

    settings_expander_card(
        ui,
        AclService::Files,
        UiIcon::File,
        "接收文件",
        move || {
            if paused.get() {
                return "已暂停".to_owned();
            }
            let (supported, enabled, denied, folder) = files_info.get();
            if !supported {
                "当前平台暂不支持".to_owned()
            } else if !enabled {
                "已关闭".to_owned()
            } else if denied > 0 {
                format!("存至 {folder} · 排除 {denied} 台")
            } else {
                format!("存至 {folder}")
            }
        },
        active_on,
        disabled,
        expanded_service,
        None,
        "保存目录与文件接收设置",
        move || ui.overlay.set(Some(Overlay::FilesOpts)),
        p,
    )
}

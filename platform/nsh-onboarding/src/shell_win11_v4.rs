//! Windows 11 Fluent 2 native shell (NavigationView + Mica TitleBar + Inline SplitView host).

use std::rc::Rc;

use miocube_types::{
    NodeId,
    host_ipc::AclService,
    notifications::NotificationPreviewPolicy as Preview,
};
use nsh_base::button;
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, when},
    prelude::*,
};

use crate::{
    InspectorSubpage, NotifSheetPage, Overlay, Route, SettingsSheetPage, Ui,
    diag_slots::{DiagStepTone, capability_fault_hint, evaluate_topbar_health},
    node::{Action, NetcheckState, RuntimeMode, Snapshot, Stage},
    theme_v4::{
        PlatformSkin, fluent_card_inset_shadow, fluent_divider_color, fluent_inspector_pane_bg,
        fluent_mica_ambient_stops, tabular_text,
    },
    ui_icons::{FLUENT_ICON_STROKE, UiIcon, icon_view, icon_with_stroke},
    ui_kit::{UiPalette, fluent_content_dialog},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum GlobalFaultBannerKey {
    None,
    ServiceDown {
        #[cfg(windows)]
        service_attached: bool,
    },
    NoInterface,
    CaptivePortal,
}

const BANNER_NO_INTERFACE_KEY: &str = "banner:no_interface";
const BANNER_CAPTIVE_PORTAL_KEY: &str = "banner:captive_portal";

fn evaluate_global_fault_banner_key(ui: Ui) -> (PlatformSkin, GlobalFaultBannerKey) {
    let skin = ui.skin();
    let raw_key = ui.state.with(|s| {
        #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
        if s.web["offline"] == true {
            return GlobalFaultBannerKey::ServiceDown {
                #[cfg(windows)]
                service_attached: false,
            };
        }
        let n0_disconnected = matches!(
            s.runtime_mode,
            RuntimeMode::ServiceAttached {
                pipe_connected: false,
                ..
            }
        ) || (!s.network_paused
            && matches!(s.stage, Stage::Down | Stage::Unavailable));
        if n0_disconnected {
            return GlobalFaultBannerKey::ServiceDown {
                #[cfg(windows)]
                service_attached: s.runtime_mode.is_service_attached(),
            };
        }
        let n0_ok = !s.network_paused
            && !matches!(s.stage, Stage::Down | Stage::Unavailable | Stage::Starting);
        if !n0_ok {
            return GlobalFaultBannerKey::None;
        }

        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        let (connected_peers, wan_or_relay_peers) = {
            let raw = s.links.fleet_link_facts();
            (raw.connected_peers, raw.wan_or_relay_peers)
        };
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        let (connected_peers, wan_or_relay_peers) = (0usize, 0usize);

        let no_interface = connected_peers == 0
            && matches!(
                &s.netcheck,
                NetcheckState::Ready(report)
                    if report.local_ipv4 == Some(false) && report.local_ipv6 == Some(false)
            );
        if no_interface {
            return GlobalFaultBannerKey::NoInterface;
        }

        let online_count = connected_peers.max(
            s.devices
                .iter()
                .filter(|d| !d.own && crate::devices_v3::device_connection(s, d).1)
                .count(),
        );
        let captive_portal = online_count == 0
            && wan_or_relay_peers == 0
            && matches!(
                &s.netcheck,
                NetcheckState::Ready(report) if report.captive_portal_suspected == Some(true)
            );
        if captive_portal {
            return GlobalFaultBannerKey::CaptivePortal;
        }
        GlobalFaultBannerKey::None
    });

    let key = match raw_key {
        GlobalFaultBannerKey::NoInterface
            if ui.is_global_banner_dismissed(BANNER_NO_INTERFACE_KEY) =>
        {
            GlobalFaultBannerKey::None
        }
        GlobalFaultBannerKey::CaptivePortal
            if ui.is_global_banner_dismissed(BANNER_CAPTIVE_PORTAL_KEY) =>
        {
            GlobalFaultBannerKey::None
        }
        other => other,
    };

    (skin, key)
}

fn render_memoized_global_fault_banner(
    ui: Ui,
    skin: PlatformSkin,
    key: GlobalFaultBannerKey,
    p: UiPalette,
) -> Option<View> {
    let (is_red, title, detail, primary_label, dismiss_key): (
        bool,
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
    ) = match key {
        GlobalFaultBannerKey::None => return None,
        GlobalFaultBannerKey::ServiceDown { .. } => (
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
        GlobalFaultBannerKey::NoInterface => (
            true,
            "未检测到 Wi-Fi 或有线网络",
            "请连接 Wi-Fi 或网线，恢复后自动重连设备。",
            "重新检测",
            Some(BANNER_NO_INTERFACE_KEY),
        ),
        GlobalFaultBannerKey::CaptivePortal => (
            false,
            "当前 Wi-Fi 需要网页登录认证",
            "请先在浏览器完成认证登录，再点击重新检测。",
            "重新检测",
            Some(BANNER_CAPTIVE_PORTAL_KEY),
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

    let (radius, btn_radius, btn_h, btn_px, close_size) = match skin {
        PlatformSkin::FluentWin11 => (6.0, 4.0, 32.0, 12.0, 32.0),
        PlatformSkin::AppleDesktop => (14.0, 8.0, 28.0, 10.0, 28.0),
        PlatformSkin::Material3Android => (20.0, 999.0, 48.0, 16.0, 48.0),
    };

    let mut action_btn = button()
        .accessibility_label(Some(SharedString::from(primary_label)))
        .flex_shrink_0()
        .h(px(btn_h))
        .px(px(btn_px))
        .rounded(px(btn_radius))
        .bg(btn_bg)
        .items_center()
        .justify_center()
        .active(|s| s.opacity(0.84))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || match key {
            GlobalFaultBannerKey::ServiceDown {
                #[cfg(windows)]
                service_attached,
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
            GlobalFaultBannerKey::NoInterface | GlobalFaultBannerKey::CaptivePortal => {
                ui.send(Action::RunNetcheck);
            }
            GlobalFaultBannerKey::None => {}
        })
        .child(
            tabular_text(primary_label)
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

    if let Some(dkey) = dismiss_key {
        controls = controls.child(
            button()
                .accessibility_label(Some(SharedString::from("关闭此提示")))
                .size(px(close_size))
                .flex_shrink_0()
                .rounded(px(btn_radius))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(if is_red { p.red_border } else { p.amber_border }))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .items_center()
                .justify_center()
                .on_press(move || ui.dismiss_global_banner(dkey.to_owned()))
                .child(icon_view(
                    UiIcon::Close,
                    if skin == PlatformSkin::Material3Android {
                        16.0
                    } else {
                        13.0
                    },
                    ink,
                )),
        );
    }

    let mut banner = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(if skin == PlatformSkin::Material3Android {
            10.0
        } else {
            9.0
        }))
        .rounded(px(radius))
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
                            tabular_text(title)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ink)
                                .truncate(),
                        )
                        .child(
                            tabular_text(detail)
                                .text_size(px(11.5))
                                .text_color(ink)
                                .truncate(),
                        ),
                ),
        )
        .child(controls);

    match skin {
        PlatformSkin::FluentWin11 => {
            banner = banner.mx(px(16.0)).mt(px(10.0));
        }
        PlatformSkin::Material3Android => {
            banner = banner.mx(px(16.0)).mt(px(6.0)).mb(px(4.0));
        }
        PlatformSkin::AppleDesktop => {}
    }

    Some(banner)
}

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
                .text_color(p.text_2),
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
                    p.switch_off_border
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
        .border_b_color(p.ctrl_border_bottom)
        .hover(move |s| s.bg(p.bg_hover))
        .active(|s| s.opacity(0.85))
        .disabled_style(|s| s.opacity(0.45))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(if compact { 12.0 } else { 12.5 }))
                .font_weight(FontWeight::NORMAL)
                .text_color(p.text_1),
        )
        .into_element()
}

fn fluent_primary_button(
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
        .h(px(if compact { 26.0 } else { 32.0 }))
        .px(px(if compact { 10.0 } else { 14.0 }))
        .rounded(px(4.0))
        .bg(p.accent)
        .hover(move |s| s.bg(p.accent_hover))
        .active(|s| s.opacity(0.85))
        .disabled_style(|s| s.opacity(0.45))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(if compact { 12.0 } else { 12.5 }))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.on_accent),
        )
        .into_element()
}

fn apply_shell_mica_chrome(v: View, p: UiPalette) -> View {
    let (c1, c2, c3) = fluent_mica_ambient_stops(p);
    v.bg_linear_to_br()
        .gradient_from(c1)
        .gradient_via(c2)
        .gradient_to(c3)
}

pub(crate) fn render_screen(ui: Ui, p: UiPalette) -> AnyElement {
    // Auto-collapse inspector silently if the selected peer leaves the member list.
    effect(move || {
        if let Some(peer_id) = ui.selected_inspector_peer.get() {
            let exists = ui
                .state
                .with(|s| s.devices.iter().any(|d| !d.own && d.id == peer_id));
            if !exists {
                ui.inspector_subpage.set(InspectorSubpage::Main);
                ui.selected_inspector_peer.set(None);
            }
        }
    });

    // Auto-collapse Dev SplitView drawer when navigating away from Route::Dev.
    effect(move || {
        if ui.route.get() != Route::Dev && ui.dev_drawer.get_untracked().is_some() {
            ui.dev_drawer.set(None);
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

    let split_view_slot = dynamic(move || {
        let route = ui.route.get();
        if route == Route::Devices {
            return active_inspector_peer.get().map(|peer_id| {
                view()
                    .flex_col()
                    .flex_shrink_0()
                    .w(px(344.0))
                    .min_h(px(0.0))
                    .bg(Color::TRANSPARENT)
                    .border_l_1()
                    .border_color(p.border)
                    .overflow_hidden()
                    .child(crate::inspector_win11_v4::render_inspector(ui, peer_id, p))
                    .into_element()
            });
        }
        if route == Route::Dev && ui.dev_drawer.with(Option::is_some) {
            return crate::dev_lens_v4::render_win11_drawer(ui).map(|drawer| {
                view()
                    .flex_col()
                    .flex_shrink_0()
                    .w(px(344.0))
                    .min_h(px(0.0))
                    .bg(fluent_inspector_pane_bg(p))
                    .border_l_1()
                    .border_color(p.border)
                    .overflow_hidden()
                    .child(drawer)
                    .into_element()
            });
        }
        None
    });

    let fault_banner_key = computed(move || evaluate_global_fault_banner_key(ui));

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
                .child(dynamic(move || {
                    let (skin, key) = fault_banner_key.get();
                    render_memoized_global_fault_banner(ui, skin, key, p)
                }))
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
        .child(split_view_slot);

    let body = view()
        .flex_row()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .child(render_nav_rail(ui, p))
        .child(main_stage);

    let pending_leave_dialog = dynamic(move || {
        ui.pending_leave_route.get().map(|target| {
            let target_discard = target.clone();
            fluent_content_dialog(
                &p,
                "放弃未保存的网络策略更改？",
                text("你在网络接入策略中的修改尚未应用。离开当前页面将丢失未保存的更改。")
                    .text_size(px(13.0))
                    .text_color(p.text_2)
                    .into_element(),
                view()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(fluent_secondary_button(
                        "继续编辑",
                        false,
                        true,
                        p,
                        move || {
                            ui.pending_leave_route.set(None);
                        },
                    ))
                    .child(fluent_primary_button(
                        "放弃并离开",
                        false,
                        true,
                        p,
                        move || {
                            let reopen_diag = ui.route.get_untracked()
                                == Route::SettingsPage(SettingsSheetPage::RelayFromDiag)
                                && ui.settings_relay_return_route.get_untracked().as_ref()
                                    == Some(&target_discard);
                            ui.net_policy_dirty.set(false);
                            ui.settings_relay_return_route.set(None);
                            ui.force_navigate(target_discard.clone());
                            if reopen_diag {
                                ui.open_diag(None);
                            }
                        },
                    ))
                    .into_element(),
                move || {
                    ui.pending_leave_route.set(None);
                },
            )
        })
    });

    apply_shell_mica_chrome(
        view()
            .relative()
            .flex_col()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0)),
        p,
    )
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
        .child(pending_leave_dialog)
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
        if let Some(viewer_id) = ui.snapshot_desktop_stream_active_viewer() {
            let peer_name = ui
                .state
                .with_untracked(|s| crate::peer_label(&s.devices, &viewer_id));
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
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                        .on_press(move || {
                            #[cfg(any(
                                windows,
                                target_os = "android",
                                test,
                                not(feature = "host-runtime")
                            ))]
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

        let (label, kind, is_fault) = status_info.get();
        // Keep the Win11 titlebar serene on all pages: only surface active KVM control
        // or critical red fault pills (active screen-viewer red pill is handled above).
        // Routine Green / Muted / BlueInfo and slow-relay Amber pills belong on page headers/cards.
        if matches!(
            kind,
            TitleStatusKind::Green
                | TitleStatusKind::Muted
                | TitleStatusKind::BlueInfo
                | TitleStatusKind::Amber
        ) {
            return view().into_element();
        }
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
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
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
                tabular_text(label)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink),
            )
            .into_element()
    });

    view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .h(px(36.0))
        .pl(px(16.0))
        .bg(Color::TRANSPARENT)
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(10.0))
                .child(icon_with_stroke(
                    UiIcon::Brand,
                    16.0,
                    p.accent,
                    FLUENT_ICON_STROKE,
                ))
                .child(
                    text("MioCube")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(p.text_1),
                ),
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
                .child(status_slot)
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
            UiIcon::HostSliders,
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
                        move || nav_item(ui, "私网节点", UiIcon::Mesh, Route::Mesh, mesh_sel, p),
                    ))
            },
        ))
        .child(view().flex_1())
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
            .child(icon_with_stroke(icon, 17.0, icon_color, FLUENT_ICON_STROKE));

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
    if cfg!(target_os = "android") && service == AclService::DesktopInput {
        return 0;
    }
    let Some(row) = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == service))
    else {
        return 0;
    };
    snapshot
        .devices
        .iter()
        .filter(|d| !d.own)
        .filter_map(|d| d.id.parse::<NodeId>().ok())
        .filter(|nid| {
            !crate::settings_sheet_v4::acl_peer_allowed(
                row.members_default_allow,
                &row.peer_rules,
                nid,
            )
        })
        .count()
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
    let expanded_service = ui.local_host_expanded;

    let mute_tick = signal(0u64);
    nsh_core::element::set_interval(std::time::Duration::from_secs(30), move || {
        mute_tick.update(|n| *n = n.wrapping_add(1));
    });

    let header = view()
        .flex_col()
        .gap(px(4.0))
        .child(
            text("本机协作")
                .text_size(px(26.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
        .child(
            text("控制其他设备访问本机的能力，与单机设备权限实时双向同步。")
                .text_size(px(12.5))
                .text_color(p.text_2),
        );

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
            .bg(p.amber_soft)
            .border_1()
            .border_color(p.amber_border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon_with_stroke(
                        UiIcon::Pause,
                        15.0,
                        p.amber_ink,
                        FLUENT_ICON_STROKE,
                    ))
                    .child(
                        text("同步已暂停 · 恢复同步后可切换并启用本机协作能力")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.amber_ink),
                    ),
            )
            .child(fluent_primary_button("恢复同步", true, true, p, move || {
                ui.send(Action::ResumeNetwork);
            }))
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
        .border_t_color(fluent_divider_color(p))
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

fn expander_action_row(
    title: impl Into<String>,
    subtitle: impl Into<String>,
    button_label: &'static str,
    enabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> View {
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
        .border_t_color(fluent_divider_color(p))
        .child(
            view()
                .flex_col()
                .gap(px(2.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    text(title.into())
                        .text_size(px(13.5))
                        .text_color(p.text_1)
                        .truncate(),
                )
                .child(
                    tabular_text(subtitle.into())
                        .text_size(px(12.0))
                        .text_color(p.text_2)
                        .truncate(),
                ),
        )
        .child(fluent_secondary_button(button_label, true, enabled, p, on_press))
}

fn expander_peer_rows(
    ui: Ui,
    service: AclService,
    service_enabled: bool,
    p: UiPalette,
) -> AnyElement {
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
                    if online {
                        conn_label
                    } else {
                        "离线".to_owned()
                    },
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
                            tabular_text(status_label)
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
    inline_subprefs: impl Fn() -> AnyElement + 'static,
    p: UiPalette,
) -> View {
    let toggle_label = SharedString::from(format!("开关{title}"));
    let expand_label = SharedString::from(format!("展开{title}选项"));
    let is_expanded = computed(move || expanded_service.get() == Some(service));
    let inline_subprefs = Rc::new(inline_subprefs);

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
                        .child(icon_with_stroke(
                            icon,
                            17.0,
                            if on { p.text_1 } else { p.text_2 },
                            FLUENT_ICON_STROKE,
                        ))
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
                            tabular_text(subtitle)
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
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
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
                        .child(dynamic(move || {
                            let chev = if is_expanded.get() {
                                UiIcon::ChevronDown
                            } else {
                                UiIcon::ChevronRight
                            };
                            icon_with_stroke(chev, 13.0, p.text_2, FLUENT_ICON_STROKE)
                        })),
                ),
        );

    let expanded_body = when(is_expanded, move || {
        let render_sub = inline_subprefs.clone();
        view()
            .flex_col()
            .bg(p.bg_subtle)
            .child(render_sub())
            .child(dynamic(move || {
                expander_peer_rows(ui, service, active_on.get(), p)
            }))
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

    let mut card = view()
        .flex_col()
        .rounded(px(4.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border);
    if let Some(sheen) = fluent_card_inset_shadow(p) {
        card = card.shadow([sheen]);
    }
    card.child(parent_row)
        .child(fault_strip)
        .child(expanded_body)
}

fn render_kvm_card(
    ui: Ui,
    paused: Memo<bool>,
    expanded_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> View {
    let kvm = computed(move || {
        let enabled_helper = ui.snapshot_desktop_input_enabled();
        ui.state.with(|s| {
            let denied = local_service_denied_count(s, AclService::DesktopInput);
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            {
                let st = s.desktop_input.status();
                (
                    st.capable,
                    st.enabled || enabled_helper,
                    st.controlling.map(|k| k.to_string()),
                    st.controlled_by.map(|k| k.to_string()),
                    st.arrangement
                        .as_ref()
                        .map(|a| a.placements().len())
                        .unwrap_or(0),
                    denied,
                )
            }
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            {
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
                let enabled = row.map(|r| r.enabled).unwrap_or(enabled_helper);
                (capable, enabled, None::<String>, None::<String>, 0usize, denied)
            }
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
        move || {
            view()
                .flex_col()
                .child(dynamic(move || {
                    let is_disabled = disabled.get();
                    expander_toggle_row(
                        "锁屏时同步锁定其他设备",
                        Some("本机锁定时同步锁定参与跨屏键鼠的其他设备"),
                        move || {
                            ui.state
                                .with(Snapshot::effective_daily_subprefs)
                                .desktop_input_sync_lock_screen
                        },
                        is_disabled,
                        move |next| {
                            let mut prefs =
                                ui.state.with_untracked(Snapshot::effective_daily_subprefs);
                            prefs.desktop_input_sync_lock_screen = next;
                            ui.send(Action::SetDailySubprefs(prefs));
                        },
                        p,
                    )
                }))
                .child(expander_action_row(
                    "多屏桌垫编排",
                    "拖动屏幕拼接边沿，设置滑边跨屏位置",
                    "编排屏幕",
                    true,
                    move || ui.overlay.set(Some(Overlay::DeskMat)),
                    p,
                ))
                .into_element()
        },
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
        let viewer_id = ui.snapshot_desktop_stream_active_viewer();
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
            let enabled = crate::daily_service_enabled_in(s, false, AclService::DesktopStream);
            let viewer = viewer_id.as_deref().map(|id| crate::peer_label(&s.devices, id));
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
        move || {
            let mut sub = view().flex_col();
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            {
                sub = sub.child(dynamic(move || {
                    let is_disabled = disabled.get();
                    expander_toggle_row(
                        "被观看时自动静音本机扬声器",
                        Some("声音仅传给观看方，避免本机外放干扰"),
                        move || ui.state.with(|s| s.desktop_stream.host_mute_enabled()),
                        is_disabled,
                        move |next| {
                            ui.send(Action::DesktopStream(
                                crate::desktop_stream::Action::UpdatePrefs(
                                    miocube_types::desktop_stream::ViewerPrefsPatch::HostMuteEnabled(
                                        next,
                                    ),
                                ),
                            ));
                        },
                        p,
                    )
                }));
            }
            sub = sub.child(dynamic(move || {
                stream_info.with(|(_, _, viewer, _)| viewer.clone()).map(|who| {
                    expander_action_row(
                        format!("{who} 正在观看本机桌面"),
                        "可随时立即断开当前远端桌面会话",
                        "断开观看",
                        true,
                        move || {
                            #[cfg(any(
                                windows,
                                target_os = "android",
                                test,
                                not(feature = "host-runtime")
                            ))]
                            ui.send(Action::DesktopStream(
                                crate::desktop_stream::Action::DisconnectViewer,
                            ));
                            ui.show_toast("已断开远端桌面观看会话".into());
                        },
                        p,
                    )
                })
            }));
            sub.into_element()
        },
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
        move || {
            dynamic(move || {
                let is_disabled = disabled.get();
                expander_toggle_row(
                    "同步剪贴板图片",
                    Some("复制截图与图片时同步传输到信任设备"),
                    move || {
                        ui.state
                            .with(Snapshot::effective_daily_subprefs)
                            .clipboard_allow_images
                    },
                    is_disabled,
                    move |next| {
                        let mut prefs =
                            ui.state.with_untracked(Snapshot::effective_daily_subprefs);
                        prefs.clipboard_allow_images = next;
                        ui.send(Action::SetDailySubprefs(prefs));
                    },
                    p,
                )
            })
            .into_element()
        },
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
        move || {
            let preview_row = view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .min_h(px(48.0))
                .pl(px(48.0))
                .pr(px(50.0))
                .py(px(8.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            text("隐私预览")
                                .text_size(px(13.5))
                                .text_color(p.text_1),
                        )
                        .child(
                            text("控制锁屏与桌面通知弹窗的可见内容")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || {
                    let cur = ui.notifications.preview.get();
                    let active_bg = crate::theme_v4::fluent_segmented_active_bg(p);
                    let mut bar = view()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .p(px(2.0))
                        .rounded(px(4.0))
                        .bg(p.bg_well)
                        .border_1()
                        .border_color(p.border);
                    for (label, policy) in [
                        ("始终显示", Preview::Always),
                        ("解锁后预览", Preview::WhenUnlocked),
                        ("仅显示来源", Preview::Never),
                    ] {
                        let sel = cur == policy;
                        bar = bar.child(
                            button()
                                .accessibility_label(Some(SharedString::from(format!(
                                    "通知隐私预览：{label}"
                                ))))
                                .selected(sel)
                                .h(px(26.0))
                                .px(px(9.0))
                                .rounded(px(3.0))
                                .bg(if sel { active_bg } else { Color::TRANSPARENT })
                                .border_1()
                                .border_color(if sel {
                                    p.border_strong
                                } else {
                                    Color::TRANSPARENT
                                })
                                .hover(move |s| s.bg(if sel { active_bg } else { p.bg_hover }))
                                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                                .items_center()
                                .justify_center()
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
                                        .text_size(px(11.5))
                                        .font_weight(if sel {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if sel { p.text_1 } else { p.text_2 }),
                                ),
                        );
                    }
                    bar
                }));

            view()
                .flex_col()
                .child(dynamic(move || {
                    let is_disabled = disabled.get();
                    expander_toggle_row(
                        "收到提醒时播放提示音",
                        Some("有来自其他设备的新通知时在本机播放提示音"),
                        move || {
                            ui.state
                                .with(Snapshot::effective_daily_subprefs)
                                .notification_sound_enabled
                        },
                        is_disabled,
                        move |next| {
                            let mut prefs =
                                ui.state.with_untracked(Snapshot::effective_daily_subprefs);
                            prefs.notification_sound_enabled = next;
                            ui.send(Action::SetDailySubprefs(prefs));
                        },
                        p,
                    )
                }))
                .child(dynamic(move || {
                    let _ = mute_tick.get();
                    let is_disabled = disabled.get();
                    expander_toggle_row(
                        "专注静音 30 分钟",
                        Some("开启后 30 分钟内暂不弹出新通知"),
                        move || {
                            let _ = mute_tick.get();
                            ui.is_muted_now()
                        },
                        is_disabled,
                        move |_| {
                            ui.toggle_mute_30m();
                        },
                        p,
                    )
                }))
                .child(preview_row)
                .into_element()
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
        let folder_label = ui
            .snapshot_files_receive_folder()
            .unwrap_or_else(|| "下载".to_owned());
        let active_count = ui.snapshot_files_active_count();
        ui.state.with(|s| {
            let acl_row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| acl.services.iter().find(|r| r.service == AclService::Files));
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            let enabled = crate::daily_service_enabled_in(s, false, AclService::Files);
            let denied = local_service_denied_count(s, AclService::Files);
            (supported, enabled, denied, folder_label, active_count)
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
            let (supported, enabled, denied, folder, active_count) = files_info.get();
            if !supported {
                "当前平台暂不支持".to_owned()
            } else if !enabled {
                "已关闭".to_owned()
            } else if active_count > 0 {
                format!("存至 {folder} · {active_count} 个传输中")
            } else if denied > 0 {
                format!("存至 {folder} · 排除 {denied} 台")
            } else {
                format!("存至 {folder}")
            }
        },
        active_on,
        disabled,
        expanded_service,
        move || {
            dynamic(move || {
                let (_, _, _, folder, active_count) = files_info.get();
                let desc = if active_count > 0 {
                    format!("当前保存目录：{folder} · {active_count} 个文件传输进行中")
                } else {
                    format!("当前保存目录：{folder}")
                };
                expander_action_row(
                    "保存位置",
                    desc,
                    "更改目录",
                    true,
                    move || ui.overlay.set(Some(Overlay::FilesOpts)),
                    p,
                )
            })
            .into_element()
        },
        p,
    )
}

pub(crate) fn render_day0_shell(ui: Ui, body: AnyElement) -> AnyElement {
    let p = ui.palette();
    let titlebar = view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .h(px(36.0))
        .pl(px(16.0))
        .bg(Color::TRANSPARENT)
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(10.0))
                .child(icon_with_stroke(
                    UiIcon::Brand,
                    16.0,
                    p.accent,
                    FLUENT_ICON_STROKE,
                ))
                .child(
                    text("MioCube")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(p.text_1),
                ),
        )
        .child(
            view()
                .flex_1()
                .h_full()
                .min_w(px(20.0))
                .window_drag(true),
        )
        // Reserve 140px safe zone for native Windows Caption Controls (Min/Max/Close).
        .child(view().w(px(140.0)).h_full().flex_shrink_0());

    apply_shell_mica_chrome(
        view()
            .flex_col()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0)),
        p,
    )
    .child(titlebar)
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .mx(px(8.0))
                .mb(px(8.0))
                .rounded(px(8.0))
                .bg(p.bg_canvas)
                .border_1()
                .border_color(p.border)
                .overflow_hidden()
                .child(body),
        )
        .into_element()
}

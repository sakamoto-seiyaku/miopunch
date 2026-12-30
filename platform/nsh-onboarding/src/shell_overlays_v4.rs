//! Shell-level overlays and floating widgets (v4):
//! - `render_status_popover`: lightweight top-left popover anchored below status pill
//! - `render_diag_sheet`: 620px three-tier self-diagnostics sheet
//! - `render_add_device_sheet`: 480px three-subpage add-device / approval / invites sheet
//! - `render_live_pill`: floating dark-charcoal bottom activity capsule + expandable queue drawer

use std::{
    collections::BTreeSet,
    net::IpAddr,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use miocube_types::host_ipc::{
    LocalApiAccessTier, LocalApiNetcheckSummary, LocalApiSecret, RelayProbeOutcome,
};
use nsh_base::{ButtonElement, button, input};
use nsh_core::{
    Color, LineHeight,
    element::{clipboard_text, dynamic, each, set_clipboard_text, set_interval, when},
    prelude::*,
};

use crate::{
    AddDeviceSheetPage, NotifSheetPage, Overlay, Route, SettingsSheetPage, Ui,
    diag_slots::{
        DiagActionKind, DiagStepRow, DiagStepTone, evaluate_global_checkup, evaluate_peer_checkup,
        evaluate_topbar_health, format_checkup_clipboard_summary,
    },
    diagnostics::{self, Summary},
    node::{
        AclService, Action, HostFeaturesSnapshot, NetcheckReport, NetcheckState,
        OneShotSecretKind, PrecodeState, Snapshot,
    },
    onboarding_v3::{QrCallbacks, camera_button, load_qr_button, received_link},
    recovery_v3::button_row,
    settings_sheet_v4::{netcheck_summary_badge, netcheck_summary_tone, sanitize_relay_name},
    theme_v4::{
        PlatformSkin, elevated_pill_shadow_color, fluent_dialog_shadow, qr_quiet_zone_bg,
        tabular_text, with_tabular_nums,
    },
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs,
        apple_group_card, apple_list_row, apple_seg_bar, apple_seg_item, apple_sheet, badge,
        copy_local_only_secret, fluent_content_dialog, inline_note, m3_bottom_sheet,
        m3_bottom_sheet_with_cancel, section_block_header, short_node_id, status_dot,
    },
};
#[cfg(windows)]
use crate::node::RuntimeMode;

fn skin_card(skin: PlatformSkin, p: UiPalette) -> View {
    match skin {
        PlatformSkin::FluentWin11 => view()
            .flex_col()
            .w_full()
            .rounded(px(6.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .overflow_hidden(),
        PlatformSkin::Material3Android => view()
            .flex_col()
            .w_full()
            .rounded(px(18.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .overflow_hidden(),
        PlatformSkin::AppleDesktop => apple_group_card(p),
    }
}

fn skin_list_row(skin: PlatformSkin, p: UiPalette, border_top: bool) -> View {
    match skin {
        PlatformSkin::FluentWin11 => view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .min_h(px(40.0))
            .px(px(14.0))
            .py(px(10.0))
            .when(border_top, |v| v.border_t_1().border_t_color(p.border)),
        PlatformSkin::Material3Android => view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .min_h(px(48.0))
            .px(px(16.0))
            .py(px(12.0))
            .when(border_top, |v| v.border_t_1().border_t_color(p.border)),
        PlatformSkin::AppleDesktop => apple_list_row(p, border_top),
    }
}

fn skin_btn_sm(
    skin: PlatformSkin,
    label: impl AsRef<str>,
    variant: ButtonVariant,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let base = action_button_sm(label, variant, p, on_press);
    match skin {
        PlatformSkin::FluentWin11 => base.h(px(32.0)).px(px(12.0)).rounded(px(4.0)),
        PlatformSkin::Material3Android => base.h(px(48.0)).px(px(16.0)).rounded_full(),
        PlatformSkin::AppleDesktop => base,
    }
}

fn skin_btn_xs(
    skin: PlatformSkin,
    label: impl AsRef<str>,
    variant: ButtonVariant,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let base = action_button_xs(label, variant, p, on_press);
    match skin {
        PlatformSkin::FluentWin11 => base.h(px(30.0)).px(px(10.0)).rounded(px(4.0)),
        PlatformSkin::Material3Android => base.h(px(48.0)).px(px(14.0)).rounded_full(),
        PlatformSkin::AppleDesktop => base,
    }
}

fn skin_btn_primary(
    skin: PlatformSkin,
    label: impl AsRef<str>,
    variant: ButtonVariant,
    enabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> ButtonElement {
    let base = action_button(label, variant, enabled, on_press, p);
    match skin {
        PlatformSkin::FluentWin11 => base.h(px(32.0)).rounded(px(4.0)),
        PlatformSkin::Material3Android => base.h(px(48.0)).rounded_full(),
        PlatformSkin::AppleDesktop => base,
    }
}

fn skin_chevron(skin: PlatformSkin, p: UiPalette) -> Option<AnyElement> {
    match skin {
        PlatformSkin::FluentWin11 => {
            Some(icon_view(UiIcon::ChevronRight, 14.0, p.text_3).into_element())
        }
        PlatformSkin::Material3Android => None,
        PlatformSkin::AppleDesktop => Some(
            text("›")
                .text_size(px(15.0))
                .text_color(p.text_3)
                .into_element(),
        ),
    }
}

fn skin_seg_bar(skin: PlatformSkin, p: UiPalette) -> View {
    match skin {
        PlatformSkin::FluentWin11 => apple_seg_bar(p).rounded(px(6.0)),
        PlatformSkin::Material3Android => apple_seg_bar(p).rounded_full().p(px(4.0)),
        PlatformSkin::AppleDesktop => apple_seg_bar(p),
    }
}

fn skin_seg_item(
    skin: PlatformSkin,
    label: impl AsRef<str>,
    active: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    match skin {
        PlatformSkin::AppleDesktop => apple_seg_item(label, active, on_press, p),
        PlatformSkin::FluentWin11 | PlatformSkin::Material3Android => {
            let label = label.as_ref().to_owned();
            let (h, radius) = match skin {
                PlatformSkin::FluentWin11 => (32.0, 4.0),
                PlatformSkin::Material3Android => (48.0, 999.0),
                PlatformSkin::AppleDesktop => (28.0, 8.0),
            };
            button()
                .accessibility_label(Some(SharedString::from(label.clone())))
                .flex_1()
                .h(px(h))
                .px(px(10.0))
                .rounded(px(radius))
                .items_center()
                .justify_center()
                .bg(if active {
                    p.bg_elevated
                } else {
                    Color::TRANSPARENT
                })
                .when(active, |b| b.border_1().border_color(p.border_strong))
                .when(!active, |b| b.hover(move |s| s.bg(p.bg_hover)))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(on_press)
                .child(
                    tabular_text(label)
                        .text_size(px(12.5))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if active { p.text_1 } else { p.text_2 }),
                )
                .into_element()
        }
    }
}

// ===========================================================================
// 1. Status Popover (`render_status_popover`)
// ===========================================================================

/// Transparent click-away scrim + skin-anchored 100%-opaque floating status popover card.
pub(crate) fn render_status_popover(ui: Ui, p: UiPalette) -> AnyElement {
    let skin = ui.skin();
    let state = ui.state;
    let self_name = computed(move || {
        state.with(|s| {
            s.display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "本机".to_owned())
        })
    });
    let paused = computed(move || state.with(|s| s.network_paused));
    let topbar_health = computed(move || evaluate_topbar_health(ui));

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    let controlling_target = computed(move || {
        state.with(|s| {
            s.desktop_input
                .status()
                .controlling
                .map(|peer| crate::peer_label(&s.devices, &peer.to_string()))
        })
    });

    let popover_radius = match skin {
        PlatformSkin::FluentWin11 => 8.0,
        PlatformSkin::AppleDesktop => 14.0,
        PlatformSkin::Material3Android => 24.0,
    };

    let popover_card = view()
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(popover_radius))
        .bg(p.bg_elevated)
        .border_1()
        .border_color(p.border_strong)
        .shadow([BoxShadow {
            offset_y: px(16.0),
            blur: px(40.0),
            color: fluent_dialog_shadow(p),
            ..BoxShadow::default()
        }])
        // Header: self device name + unified health headline/subline + status dot
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(4.0))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            text(move || format!("本机 · {}", self_name.get()))
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            tabular_text(move || topbar_health.with(|h| h.popover_headline.clone()))
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        )
                        .child(dynamic(move || {
                            let sub = topbar_health.with(|h| h.popover_subline.clone());
                            (!sub.is_empty()).then(|| {
                                tabular_text(sub)
                                    .text_size(px(11.5))
                                    .text_color(p.text_3)
                            })
                        })),
                )
                .child(dynamic(move || {
                    status_dot(Some(diag_tone_to_kit(topbar_health.with(|h| h.tone))), p)
                })),
        );

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    let popover_card = popover_card.child(dynamic(move || {
        controlling_target.get().map(|target| {
            skin_btn_primary(
                skin,
                format!("收回鼠标到本机（当前在 {target}）"),
                ButtonVariant::Primary,
                true,
                move || {
                    ui.send(Action::DesktopInput(
                        crate::desktop_input::Action::ForceRelease,
                    ));
                    ui.close_overlay();
                },
                p,
            )
            .w_full()
        })
    }));

    #[allow(unused_mut)]
    let mut action_card = skin_card(skin, p)
        // Row 1: Connection health check -> Diag Sheet
        .child(
            button()
                .accessibility_label(Some(SharedString::from("连接体检")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || {
                    ui.open_diag(None);
                })
                .child(
                    skin_list_row(skin, p, false)
                        .w_full()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(icon_view(UiIcon::Activity, 15.0, p.accent))
                                .child(
                                    text("连接体检")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                ),
                        )
                        .child(skin_chevron(skin, p)),
                ),
        )
        // Row 2: Pause / Resume all sync
        .child(
            skin_list_row(skin, p, true)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text(move || {
                                if paused.get() {
                                    "同步已暂停"
                                } else {
                                    "全部同步运行中"
                                }
                            })
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                if paused.get() {
                                    "本机已断开联网协作"
                                } else {
                                    "临时暂停所有跨设备连接"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    if paused.get() {
                        skin_btn_xs(skin, "恢复同步", ButtonVariant::Primary, p, move || {
                            ui.send(Action::ResumeNetwork);
                        })
                    } else {
                        skin_btn_xs(skin, "暂停同步", ButtonVariant::Secondary, p, move || {
                            ui.send(Action::PauseNetwork);
                        })
                    }
                })),
        );

    #[cfg(windows)]
    {
        let show_service_recovery = computed(move || {
            state.with(|s| {
                s.runtime_mode.background_service_controls()
                    && !matches!(
                        s.runtime_mode,
                        RuntimeMode::ServiceAttached {
                            pipe_connected: true,
                            ..
                        }
                    )
            })
        });
        action_card = action_card.child(when(show_service_recovery, move || {
            skin_list_row(skin, p, true)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text("桌面后台服务")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("后台服务未连接，点击恢复")
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                        ),
                )
                .child(skin_btn_xs(
                    skin,
                    "启动服务",
                    ButtonVariant::Primary,
                    p,
                    move || {
                        ui.send(Action::ControlBackgroundService(true));
                    },
                ))
        }));
    }

    let popover_card = popover_card.child(action_card);

    let positioned_popover: AnyElement = match skin {
        // Win11: clear 36px TitleBar + 48px NavigationView rail and align below `.w-status-drop`.
        PlatformSkin::FluentWin11 => popover_card
            .absolute()
            .top(px(88.0))
            .left(px(68.0))
            .w(px(316.0))
            .max_w(relative(0.88))
            .into_element(),
        // Android: centered below status bar + top capsule with safe-area top clearance.
        PlatformSkin::Material3Android => view()
            .w_full()
            .flex_col()
            .items_center()
            .pt_safe_area()
            .px(px(16.0))
            .child(popover_card.mt(px(64.0)).w(px(336.0)).max_w(relative(1.0)))
            .into_element(),
        // AppleDesktop: preserve top-left macOS pill anchor.
        PlatformSkin::AppleDesktop => popover_card
            .absolute()
            .top(px(56.0))
            .left(px(16.0))
            .w(px(310.0))
            .max_w(relative(0.92))
            .into_element(),
    };

    view()
        .absolute()
        .inset_0()
        .child(
            view()
                .absolute()
                .inset_0()
                .bg(Color::TRANSPARENT)
                .focusable(false)
                .accessible(false)
                .on_press(move || ui.close_overlay()),
        )
        .child(positioned_popover)
        .into_element()
}

// ===========================================================================
// 2. Self-Diagnostics Sheet (`render_diag_sheet`)
// ===========================================================================

fn diag_tone_to_kit(tone: DiagStepTone) -> Tone {
    match tone {
        DiagStepTone::Green => Tone::Green,
        DiagStepTone::BlueInfo => Tone::Blue,
        DiagStepTone::Amber => Tone::Amber,
        DiagStepTone::Red => Tone::Red,
        DiagStepTone::Muted => Tone::Neutral,
    }
}

fn diag_verdict_visual(tone: DiagStepTone, p: UiPalette) -> (UiIcon, Color, Color) {
    match tone {
        DiagStepTone::Green => (UiIcon::Check, p.green_soft, p.green),
        DiagStepTone::BlueInfo => (UiIcon::Activity, p.accent_soft, p.accent),
        DiagStepTone::Amber => (UiIcon::Warning, p.amber_soft, p.amber),
        DiagStepTone::Red => (UiIcon::Warning, p.red_soft, p.red),
        DiagStepTone::Muted => (UiIcon::Activity, p.bg_subtle, p.text_3),
    }
}

fn render_diag_step_indicator(tone: DiagStepTone, p: UiPalette) -> View {
    let base = view()
        .size(px(22.0))
        .flex_shrink_0()
        .rounded_full()
        .items_center()
        .justify_center();
    match tone {
        DiagStepTone::Green => base.bg(p.green_soft).child(icon_view(UiIcon::Check, 13.0, p.green)),
        DiagStepTone::BlueInfo => base
            .bg(p.accent_soft)
            .child(view().size(px(8.0)).rounded_full().bg(p.accent)),
        DiagStepTone::Amber => base.bg(p.amber_soft).child(
            text("!")
                .text_size(px(12.5))
                .font_weight(FontWeight::BOLD)
                .text_color(p.amber),
        ),
        DiagStepTone::Red => base.bg(p.red_soft).child(icon_view(UiIcon::Close, 12.0, p.red)),
        DiagStepTone::Muted => base
            .bg(p.bg_subtle)
            .child(view().size(px(7.0)).rounded_full().bg(p.dot_offline)),
    }
}

fn render_diag_steps_card(skin: PlatformSkin, steps: [DiagStepRow; 3], p: UiPalette) -> View {
    let mut card = skin_card(skin, p);
    for (idx, step) in steps.into_iter().enumerate() {
        let detail_color = match step.tone {
            DiagStepTone::Red => p.red_ink,
            DiagStepTone::Amber => p.amber_ink,
            DiagStepTone::BlueInfo => p.note_blue_ink,
            DiagStepTone::Green => p.text_2,
            DiagStepTone::Muted => p.text_3,
        };
        card = card.child(
            skin_list_row(skin, p, idx > 0)
                .items_start()
                .gap(px(10.0))
                .child(render_diag_step_indicator(step.tone, p))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            text(step.title)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            tabular_text(step.detail)
                                .text_size(px(12.0))
                                .line_height(LineHeight::Multiple(1.45))
                                .text_color(detail_color),
                        ),
                ),
        );
    }
    card
}

fn capability_service_label(service: AclService) -> &'static str {
    match service {
        AclService::DesktopInput => "共享键鼠",
        AclService::DesktopStream => "远程桌面",
        AclService::Clipboard => "通用剪贴板",
        AclService::Notifications => "通知同步",
        AclService::Files => "接收文件",
        AclService::Terminal => "远程终端",
        AclService::TcpForward => "TCP 转发",
        AclService::UdpForward => "UDP 转发",
        AclService::Web => "网页服务",
    }
}

fn open_capability_service_overlay(ui: Ui, service: AclService) {
    match service {
        AclService::Terminal
        | AclService::TcpForward
        | AclService::UdpForward
        | AclService::Web
            if matches!(
                ui.skin(),
                PlatformSkin::FluentWin11 | PlatformSkin::Material3Android
            ) =>
        {
            ui.overlay.set(None);
            ui.navigate(Route::SettingsPage(SettingsSheetPage::LocalServices));
        }
        _ => {
            let overlay = match service {
                AclService::DesktopInput => Overlay::DeskMat,
                AclService::DesktopStream => Overlay::RemoteDesktopOpts,
                AclService::Clipboard => Overlay::ClipboardOpts,
                AclService::Notifications => Overlay::NotifOpts(NotifSheetPage::Root),
                AclService::Files => Overlay::FilesOpts,
                AclService::Terminal
                | AclService::TcpForward
                | AclService::UdpForward
                | AclService::Web => Overlay::Settings(SettingsSheetPage::LocalServices),
            };
            ui.overlay.set(Some(overlay));
        }
    }
}

fn trigger_peer_probe(ui: Ui, peer_id: &str) -> bool {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        crate::links::start_peer_ping(ui, peer_id)
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = (ui, peer_id);
        false
    }
}

fn copy_diag_summary(ui: Ui, summary: Memo<Summary>) {
    let base = summary.with_untracked(Summary::to_clipboard_text);
    let _ = set_clipboard_text(format_checkup_clipboard_summary(ui, &base));
    ui.show_toast("已复制脱敏排障摘要".to_owned());
}

fn execute_diag_action(ui: Ui, summary: Memo<Summary>, kind: DiagActionKind) {
    match kind {
        DiagActionKind::RunNetcheck => {
            ui.send(Action::RunNetcheck);
        }
        DiagActionKind::ReprobeMemberDirect(peer_id) | DiagActionKind::PingPeer(peer_id) => {
            ui.send(Action::ReprobeMemberDirect {
                peer_id: peer_id.clone(),
            });
            let _ = trigger_peer_probe(ui, &peer_id);
            ui.send(Action::RunNetcheck);
        }
        DiagActionKind::DismissSlowPeer(peer_id) => {
            ui.dismiss_slow_peer(peer_id);
            ui.close_overlay();
        }
        DiagActionKind::CopySummary => {
            copy_diag_summary(ui, summary);
        }
        DiagActionKind::ResumeNetwork => {
            ui.send(Action::ResumeNetwork);
        }
        DiagActionKind::StartOrReconnectService => {
            #[cfg(windows)]
            {
                let pipe_connected = ui.state.with_untracked(|s| {
                    matches!(
                        s.runtime_mode,
                        RuntimeMode::ServiceAttached {
                            pipe_connected: true,
                            ..
                        }
                    )
                });
                if pipe_connected {
                    ui.send(Action::RestartBackgroundService);
                } else {
                    ui.send(Action::ControlBackgroundService(true));
                }
            }
            #[cfg(not(windows))]
            {
                ui.send(Action::Retry);
            }
        }
        DiagActionKind::EnableDataRelay => {
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            {
                ui.send(Action::MemberDataRelayEnabled(true));
            }
            #[cfg(not(any(
                windows,
                target_os = "android",
                test,
                not(feature = "host-runtime")
            )))]
            {
                ui.send(Action::RunNetcheck);
            }
        }
    }
}

/// Dual-perspective (Single-Peer / Global) minimalist self-diagnostics overlay routed by skin.
pub(crate) fn render_diag_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let skin = ui.skin();
    let state = ui.state;
    let details_open = signal(false);
    let auto_pinged_peers: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let summary = computed(move || state.with(Summary::from_snapshot));
    let netcheck_running = computed(move || state.with(|s| s.netcheck == NetcheckState::Running));

    // Single-fire auto probe when entering an offline peer's checkup view.
    effect(move || {
        let Some(peer_id) = ui.diag_focus_peer.get() else {
            return;
        };
        if auto_pinged_peers.with_untracked(|set| set.contains(&peer_id)) {
            return;
        }
        let report = evaluate_peer_checkup(ui, &peer_id);
        if report.auto_ping_needed {
            auto_pinged_peers.update(|set| {
                set.insert(peer_id.clone());
            });
            ui.send(Action::ReprobeMemberDirect {
                peer_id: peer_id.clone(),
            });
            let _ = trigger_peer_probe(ui, &peer_id);
        }
    });

    // Tier 1: Dual-perspective minimalist checkup body (Single-Peer or Global Overview)
    let primary_body = dynamic(move || {
        let running = netcheck_running.get();
        if let Some(peer_id) = ui.diag_focus_peer.get() {
            render_peer_checkup_body(ui, skin, &peer_id, running, summary, p)
        } else {
            render_global_checkup_body(ui, skin, running, summary, p)
        }
    });

    // Tier 2: Subtle collapsed technical drawer toggle (default collapsed)
    let toggle_details = dynamic(move || {
        let open = details_open.get();
        let (btn_h, btn_radius) = match skin {
            PlatformSkin::FluentWin11 => (32.0, 4.0),
            PlatformSkin::Material3Android => (48.0, 999.0),
            PlatformSkin::AppleDesktop => (30.0, 8.0),
        };
        view()
            .flex_row()
            .justify_center()
            .pt(px(2.0))
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("技术参数")))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(5.0))
                    .h(px(btn_h))
                    .px(px(14.0))
                    .rounded(px(btn_radius))
                    .bg(Color::TRANSPARENT)
                    .hover(|s| s.bg(p.bg_hover))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .on_press(move || details_open.set(!open))
                    .child(
                        text(if open { "收起技术参数" } else { "技术参数" })
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_3),
                    )
                    .child(icon_view(UiIcon::ChevronDown, 13.0, p.text_3)),
            )
    });

    // Tier 3: L2 technical parameters + redacted logs & detailed probe tools
    let expanded_body = when(
        move || details_open.get(),
        move || {
            let tech_lines_block = dynamic(move || {
                let mut lines = if let Some(peer_id) = ui.diag_focus_peer.get() {
                    evaluate_peer_checkup(ui, &peer_id).tech_lines
                } else {
                    evaluate_global_checkup(ui).tech_lines
                };
                let err_line = summary.with(Summary::error_line);
                if err_line != "最近错误：无" && !lines.iter().any(|l| l == &err_line) {
                    lines.push(err_line);
                }
                if lines.is_empty() {
                    return None;
                }
                let mut box_view = view()
                    .flex_col()
                    .gap(px(4.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(match skin {
                        PlatformSkin::FluentWin11 => 6.0,
                        PlatformSkin::Material3Android => 14.0,
                        PlatformSkin::AppleDesktop => 10.0,
                    }))
                    .bg(p.bg_well)
                    .border_1()
                    .border_color(p.border);
                for line in lines {
                    box_view = box_view.child(
                        tabular_text(line)
                            .text_size(px(11.5))
                            .line_height(LineHeight::Multiple(1.45))
                            .text_color(p.text_2),
                    );
                }
                Some(box_view)
            });

            view()
                .flex_col()
                .gap(px(12.0))
                .child(tech_lines_block)
                .child(diag_details_section(ui, skin, summary, p))
        },
    );

    let full_body = view()
        .flex_col()
        .gap(px(12.0))
        .child(primary_body)
        .child(toggle_details)
        .child(expanded_body)
        .into_element();

    match skin {
        PlatformSkin::FluentWin11 => {
            let footer = view()
                .flex_row()
                .w_full()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(skin_btn_sm(
                    skin,
                    "复制排障摘要",
                    ButtonVariant::Secondary,
                    p,
                    move || copy_diag_summary(ui, summary),
                ))
                .child(skin_btn_sm(
                    skin,
                    "关闭",
                    ButtonVariant::Primary,
                    p,
                    move || ui.close_overlay(),
                ))
                .into_element();
            fluent_content_dialog(&p, "连接体检与自诊断", full_body, footer, move || {
                ui.close_overlay();
            })
        }
        PlatformSkin::Material3Android => m3_bottom_sheet(
            &p,
            Some("连接体检与自诊断".to_owned()),
            full_body,
            move || {
                if ui.diag_focus_peer.get_untracked().is_some() {
                    ui.diag_focus_peer.set(None);
                } else {
                    ui.close_overlay();
                }
            },
        ),
        PlatformSkin::AppleDesktop => {
            apple_sheet("连接体检与自诊断", 620.0, None, move || ui.close_overlay(), p)
                .child(full_body)
                .into_element()
        }
    }
}

fn render_peer_checkup_body(
    ui: Ui,
    skin: PlatformSkin,
    peer_id: &str,
    running: bool,
    summary: Memo<Summary>,
    p: UiPalette,
) -> AnyElement {
    let report = evaluate_peer_checkup(ui, peer_id);
    let (icon, icon_bg, icon_fg) = diag_verdict_visual(report.tone, p);

    let top_bar = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("查看全网概况")))
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .h(px(match skin {
                    PlatformSkin::Material3Android => 48.0,
                    PlatformSkin::FluentWin11 => 32.0,
                    PlatformSkin::AppleDesktop => 28.0,
                }))
                .px(px(10.0))
                .rounded(px(match skin {
                    PlatformSkin::FluentWin11 => 4.0,
                    PlatformSkin::Material3Android => 999.0,
                    PlatformSkin::AppleDesktop => 8.0,
                }))
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || ui.diag_focus_peer.set(None))
                .child(
                    text("← 查看全网概况")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.accent),
                ),
        )
        .child(
            text(report.peer_name)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_3),
        );

    let verdict_card = skin_card(skin, p).child(
        view()
            .flex_row()
            .items_start()
            .gap(px(12.0))
            .p(px(14.0))
            .child(
                view()
                    .size(px(40.0))
                    .flex_shrink_0()
                    .rounded(px(match skin {
                        PlatformSkin::FluentWin11 => 6.0,
                        PlatformSkin::Material3Android => 14.0,
                        PlatformSkin::AppleDesktop => 12.0,
                    }))
                    .bg(icon_bg)
                    .items_center()
                    .justify_center()
                    .child(icon_view(icon, 20.0, icon_fg)),
            )
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(4.0))
                    .child(
                        tabular_text(report.headline)
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(LineHeight::Multiple(1.35))
                            .text_color(p.text_1),
                    )
                    .child((!report.body.is_empty()).then(|| {
                        tabular_text(report.body)
                            .text_size(px(12.5))
                            .line_height(LineHeight::Multiple(1.5))
                            .text_color(p.text_2)
                    })),
            ),
    );

    let steps_card = render_diag_steps_card(skin, report.steps, p);

    let (pri_label, pri_kind) = report.primary_action;
    let pri_running = running
        && matches!(
            pri_kind,
            DiagActionKind::RunNetcheck
                | DiagActionKind::ReprobeMemberDirect(_)
                | DiagActionKind::PingPeer(_)
        );
    let pri_btn_label = if pri_running { "探测中…" } else { pri_label };

    let mut actions_row = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0));
    if let Some((sec_label, sec_kind)) = report.secondary_action {
        let duplicated_in_win11_footer = skin == PlatformSkin::FluentWin11
            && matches!(sec_kind, DiagActionKind::CopySummary);
        if !duplicated_in_win11_footer {
            actions_row = actions_row.child(skin_btn_sm(
                skin,
                sec_label,
                ButtonVariant::Secondary,
                p,
                move || execute_diag_action(ui, summary, sec_kind.clone()),
            ));
        }
    }
    actions_row = actions_row.child(
        skin_btn_sm(skin, pri_btn_label, ButtonVariant::Primary, p, move || {
            execute_diag_action(ui, summary, pri_kind.clone())
        })
        .disabled(pri_running),
    );

    view()
        .flex_col()
        .gap(px(12.0))
        .child(top_bar)
        .child(verdict_card)
        .child(steps_card)
        .child(actions_row)
        .into_element()
}

fn render_global_checkup_body(
    ui: Ui,
    skin: PlatformSkin,
    running: bool,
    summary: Memo<Summary>,
    p: UiPalette,
) -> AnyElement {
    let report = evaluate_global_checkup(ui);
    let (icon, icon_bg, icon_fg) = diag_verdict_visual(report.tone, p);
    let (pri_label, pri_kind) = report.primary_action;
    let pri_running = running && matches!(pri_kind, DiagActionKind::RunNetcheck);
    let pri_btn_label = if pri_running { "体检中…" } else { pri_label };

    let verdict_card = skin_card(skin, p).child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .p(px(14.0))
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(180.0))
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        view()
                            .size(px(40.0))
                            .flex_shrink_0()
                            .rounded(px(match skin {
                                PlatformSkin::FluentWin11 => 6.0,
                                PlatformSkin::Material3Android => 14.0,
                                PlatformSkin::AppleDesktop => 12.0,
                            }))
                            .bg(icon_bg)
                            .items_center()
                            .justify_center()
                            .child(icon_view(icon, 20.0, icon_fg)),
                    )
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(3.0))
                            .child(
                                tabular_text(report.headline)
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .line_height(LineHeight::Multiple(1.35))
                                    .text_color(p.text_1),
                            )
                            .child((!report.subtitle.is_empty()).then(|| {
                                tabular_text(report.subtitle)
                                    .text_size(px(12.0))
                                    .line_height(LineHeight::Multiple(1.45))
                                    .text_color(p.text_2)
                            })),
                    ),
            )
            .child(
                skin_btn_sm(skin, pri_btn_label, ButtonVariant::Primary, p, move || {
                    execute_diag_action(ui, summary, pri_kind.clone())
                })
                .disabled(pri_running),
            ),
    );

    let steps_card = render_diag_steps_card(skin, report.steps, p);

    let peers_section = (!report.peer_rows.is_empty()).then(|| {
        let mut card = skin_card(skin, p);
        for (idx, row) in report.peer_rows.into_iter().enumerate() {
            let target_id = row.peer_id;
            let row_tone = diag_tone_to_kit(row.tone);
            card = card.child(
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "查看 {} 连接体检",
                        row.peer_name
                    ))))
                    .w_full()
                    .bg(Color::TRANSPARENT)
                    .hover(|s| s.bg(p.bg_hover))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .on_press(move || ui.diag_focus_peer.set(Some(target_id.clone())))
                    .child(
                        skin_list_row(skin, p, idx > 0)
                            .w_full()
                            .child(
                                text(row.peer_name)
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(with_tabular_nums(badge(row.badge, row_tone, p)))
                                    .child(skin_chevron(skin, p)),
                            ),
                    ),
            );
        }
        view()
            .flex_col()
            .gap(px(6.0))
            .child(section_block_header("设备连接状态", p))
            .child(card)
    });

    let capability_section = (!report.capability_faults.is_empty()).then(|| {
        let mut card = skin_card(skin, p);
        let dismiss_size = match skin {
            PlatformSkin::Material3Android => 48.0,
            PlatformSkin::FluentWin11 => 30.0,
            PlatformSkin::AppleDesktop => 24.0,
        };
        for (idx, (service, fault)) in report.capability_faults.into_iter().enumerate() {
            let fault_key = fault.fault_key;
            let action_btn = (!fault.action_label.is_empty()).then(|| {
                skin_btn_xs(
                    skin,
                    fault.action_label,
                    ButtonVariant::Secondary,
                    p,
                    move || open_capability_service_overlay(ui, service),
                )
            });
            card = card.child(
                skin_list_row(skin, p, idx > 0)
                    .gap(px(10.0))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(capability_service_label(service))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text(fault.summary)
                                    .text_size(px(12.0))
                                    .line_height(LineHeight::Multiple(1.4))
                                    .text_color(p.text_2),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(6.0))
                            .child(action_btn)
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("忽略此提示")))
                                    .size(px(dismiss_size))
                                    .rounded(px(match skin {
                                        PlatformSkin::FluentWin11 => 4.0,
                                        PlatformSkin::Material3Android => 999.0,
                                        PlatformSkin::AppleDesktop => 6.0,
                                    }))
                                    .bg(Color::TRANSPARENT)
                                    .hover(|s| s.bg(p.bg_hover))
                                    .focus_visible(move |s| {
                                        s.outline(px(2.0)).outline_color(p.accent)
                                    })
                                    .items_center()
                                    .justify_center()
                                    .on_press(move || ui.dismiss_capability_fault(fault_key.clone()))
                                    .child(icon_view(UiIcon::Close, 13.0, p.text_3)),
                            ),
                    ),
            );
        }
        view()
            .flex_col()
            .gap(px(6.0))
            .child(section_block_header("本机功能提示", p))
            .child(card)
    });

    view()
        .flex_col()
        .gap(px(12.0))
        .child(verdict_card)
        .child(steps_card)
        .child(peers_section)
        .child(capability_section)
        .into_element()
}

fn diag_details_section(
    ui: Ui,
    skin: PlatformSkin,
    summary: Memo<Summary>,
    p: UiPalette,
) -> AnyElement {
    let mut ops_card = skin_card(skin, p)
        // Network access policy / P2P Relay settings shortcut
        .child(
            button()
                .accessibility_label(Some(SharedString::from("P2P 中继服务器")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || {
                    if matches!(
                        skin,
                        PlatformSkin::FluentWin11 | PlatformSkin::Material3Android
                    ) {
                        ui.settings_relay_return_route
                            .set(Some(ui.route.get_untracked()));
                        ui.overlay.set(None);
                        ui.navigate(Route::SettingsPage(SettingsSheetPage::RelayFromDiag));
                    } else {
                        ui.overlay
                            .set(Some(Overlay::Settings(SettingsSheetPage::RelayFromDiag)));
                    }
                })
                .child(
                    skin_list_row(skin, p, false)
                        .w_full()
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .gap(px(2.0))
                                .child(
                                    text("网络与接入策略 / P2P 中继服务器")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("查看中继延迟状态、自定义中继优先级与成员协助转发")
                                        .text_size(px(11.5))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(skin_chevron(skin, p)),
                ),
        );

    // Desktop background service controls (Windows only)
    #[cfg(windows)]
    {
        let show_service = computed(move || {
            ui.state
                .with(|s| s.runtime_mode.background_service_controls())
        });
        let service_connected = computed(move || {
            ui.state.with(|s| {
                matches!(
                    s.runtime_mode,
                    RuntimeMode::ServiceAttached {
                        pipe_connected: true,
                        ..
                    }
                )
            })
        });
        ops_card = ops_card.child(when(show_service, move || {
            skin_list_row(skin, p, true)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            text("桌面后台系统服务")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || summary.with(|s| s.mode_line().to_owned()))
                                .text_size(px(11.5))
                                .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || {
                    let restart_btn = skin_btn_xs(
                        skin,
                        "重启服务",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            ui.send(Action::RestartBackgroundService);
                        },
                    );
                    if service_connected.get() {
                        button_row()
                            .child(restart_btn)
                            .child(skin_btn_xs(
                                skin,
                                "停止后台服务",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    ui.send(Action::ControlBackgroundService(false));
                                },
                            ))
                    } else {
                        button_row()
                            .child(skin_btn_xs(
                                skin,
                                "启动后台服务",
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    ui.send(Action::ControlBackgroundService(true));
                                },
                            ))
                            .child(restart_btn)
                    }
                }))
        }));
    }

    // Export redacted diagnostic log + copy summary
    let log_row = skin_list_row(skin, p, true)
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(2.0))
                .child(
                    text("脱敏诊断日志与摘要")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(
                    text(move || summary.with(Summary::services_line))
                        .text_size(px(11.5))
                        .text_color(p.text_2),
                ),
        )
        .child(
            button_row()
                .child(skin_btn_xs(
                    skin,
                    "复制脱敏摘要",
                    ButtonVariant::Secondary,
                    p,
                    move || copy_diag_summary(ui, summary),
                ))
                .child(when(
                    move || diagnostics::log_available(ui),
                    move || {
                        skin_btn_xs(skin, "导出脱敏日志", ButtonVariant::Primary, p, move || {
                            diagnostics::open_log(ui);
                        })
                    },
                )),
        );
    ops_card = ops_card.child(log_row);

    view()
        .flex_col()
        .gap(px(14.0))
        .child(diag_peer_links_section(ui, skin, p))
        .child(diag_netcheck_card(ui, skin, ui.netcheck_expanded, p))
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_block_header("中继、服务与脱敏日志", p))
                .child(ops_card),
        )
        .into_element()
}

fn netcheck_flag(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "是",
        Some(false) => "否",
        None => "未知",
    }
}

fn netcheck_masked_ip(ip: Option<IpAddr>) -> String {
    match ip {
        Some(IpAddr::V4(v4)) => {
            let octets = v4.octets();
            format!("{}.{}.*.*", octets[0], octets[1])
        }
        Some(IpAddr::V6(v6)) => {
            let parts = v6.segments();
            format!("{:x}:{:x}:*", parts[0], parts[1])
        }
        None => "未观测".into(),
    }
}

fn netcheck_conclusion(report: &NetcheckReport) -> &'static str {
    match report.summary_code {
        LocalApiNetcheckSummary::DirectReady => "具备直连条件",
        LocalApiNetcheckSummary::SymmetricNatRelayFallback => "NAT 映射随目标变化，可能需要中继",
        LocalApiNetcheckSummary::RelayOnly => "仅观测到中继条件",
        LocalApiNetcheckSummary::UdpRestricted => "UDP 受限",
        LocalApiNetcheckSummary::Offline => "未观测到外网连接",
    }
}

fn netcheck_redacted_export(report: &NetcheckReport) -> String {
    let mut relays: Vec<_> = report.relays.iter().collect();
    relays.sort_by_key(|r| (r.probe.rtt_ms().is_none(), r.probe.rtt_ms()));
    let relay_lines = if relays.is_empty() {
        "中继：暂无测量结果".to_owned()
    } else {
        relays
            .into_iter()
            .enumerate()
            .map(|(idx, relay)| {
                let name = format!("中继 {}", idx + 1);
                match relay.probe {
                    RelayProbeOutcome::Reachable { rtt_ms } => {
                        let best = if relay.preferred { " · 优选" } else { "" };
                        format!("{name} · {rtt_ms} ms{best}")
                    }
                    RelayProbeOutcome::TimedOut => format!("{name} · 探测超时"),
                    RelayProbeOutcome::Unreachable => format!("{name} · 不可达"),
                    RelayProbeOutcome::NotProbed => format!("{name} · 未探测"),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "本机网络体检\n采集时间（Unix 毫秒）：{}\n{} · UDP {} · IPv4 {} · IPv6 {}\n本地 IPv4：{} · 本地 IPv6：{}\nNAT 映射随目标变化：{} · NAT 回环：{}\n端口映射 UPnP / NAT-PMP / PCP：{} / {} / {}\n疑似强制门户：{}\n{}",
        report.captured_at_unix_ms,
        netcheck_conclusion(report),
        if report.udp_available {
            "可用"
        } else {
            "未确认可用"
        },
        netcheck_masked_ip(report.ipv4.as_ref().map(|e| e.address.ip())),
        netcheck_masked_ip(report.ipv6.as_ref().map(|e| e.address.ip())),
        netcheck_flag(report.local_ipv4),
        netcheck_flag(report.local_ipv6),
        netcheck_flag(report.mapping_varies_by_dest_ip),
        netcheck_flag(report.hairpinning),
        netcheck_flag(report.upnp),
        netcheck_flag(report.nat_pmp),
        netcheck_flag(report.pcp),
        netcheck_flag(report.captive_portal_suspected),
        relay_lines,
    )
}

fn netcheck_metric_chip(label: &'static str, value: String, p: UiPalette) -> View {
    view()
        .flex_col()
        .flex_1()
        .min_w(px(110.0))
        .gap(px(2.0))
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(6.0))
        .bg(p.bg_well)
        .border_1()
        .border_color(p.border)
        .child(
            text(label)
                .text_size(px(11.0))
                .text_color(p.text_3),
        )
        .child(
            tabular_text(value)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
}

/// Native UI v4 network self-check card built strictly with `UiPalette` and `tabular_nums`
/// (replaces legacy `settings_v3::netcheck_panel`).
fn diag_netcheck_card(
    ui: Ui,
    skin: PlatformSkin,
    expanded: Signal<bool>,
    p: UiPalette,
) -> AnyElement {
    let state = ui.state;
    view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("本机网络体检", p))
        .child(
            skin_card(skin, p)
                .child(
                    skin_list_row(skin, p, false)
                        .flex_wrap()
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(160.0))
                                .gap(px(4.0))
                                .child(dynamic(move || {
                                    state.with(|s| match &s.netcheck {
                                        NetcheckState::Idle => text("尚未运行本机网络体检")
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1)
                                            .into_element(),
                                        NetcheckState::Running => text("正在探测本机 NAT 与中继延迟…")
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.accent)
                                            .into_element(),
                                        NetcheckState::Failed(err) => text(format!(
                                            "体检失败 · {}",
                                            crate::sanitize_diagnostic_text(err)
                                        ))
                                        .text_size(px(12.5))
                                        .text_color(p.red_ink)
                                        .into_element(),
                                        NetcheckState::Ready(report) => view()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                text(netcheck_conclusion(report))
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_1),
                                            )
                                            .child(badge(
                                                netcheck_summary_badge(report),
                                                netcheck_summary_tone(report),
                                                p,
                                            ))
                                            .into_element(),
                                    })
                                }))
                                .child(when(
                                    move || state.with(|s| s.network_paused),
                                    move || {
                                        inline_note(
                                            "联网已暂停；体检仅检查本机，不进行出站探测。此前的结果可能反映暂停前的状态。",
                                            Tone::Amber,
                                            p,
                                        )
                                    },
                                )),
                        )
                        .child(dynamic(move || {
                            let status = state.with(|s| s.netcheck.clone());
                            let running = matches!(status, NetcheckState::Running);
                            let label = if matches!(status, NetcheckState::Idle) {
                                "运行网络体检"
                            } else if running {
                                "体检中…"
                            } else {
                                "重新体检"
                            };
                            skin_btn_sm(skin, label, ButtonVariant::Primary, p, move || {
                                ui.send(Action::RunNetcheck);
                            })
                            .disabled(running)
                        })),
                )
                .child(dynamic(move || {
                    let report = state.with(|s| match &s.netcheck {
                        NetcheckState::Ready(r) => Some(r.clone()),
                        _ => None,
                    })?;

                    let metrics_grid = view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(netcheck_metric_chip(
                            "UDP 通道",
                            if report.udp_available {
                                "可用".to_owned()
                            } else {
                                "受限 / 未确认".to_owned()
                            },
                            p,
                        ))
                        .child(netcheck_metric_chip(
                            "外网 IPv4",
                            netcheck_masked_ip(report.ipv4.as_ref().map(|e| e.address.ip())),
                            p,
                        ))
                        .child(netcheck_metric_chip(
                            "外网 IPv6",
                            netcheck_masked_ip(report.ipv6.as_ref().map(|e| e.address.ip())),
                            p,
                        ))
                        .child(netcheck_metric_chip(
                            "对称 NAT",
                            netcheck_flag(report.mapping_varies_by_dest_ip).to_owned(),
                            p,
                        ))
                        .child(netcheck_metric_chip(
                            "UPnP / PMP / PCP",
                            format!(
                                "{} / {} / {}",
                                netcheck_flag(report.upnp),
                                netcheck_flag(report.nat_pmp),
                                netcheck_flag(report.pcp)
                            ),
                            p,
                        ));

                    let mut relays: Vec<_> = report.relays.iter().collect();
                    relays.sort_by_key(|r| (r.probe.rtt_ms().is_none(), r.probe.rtt_ms()));
                    let mut relay_list = view().flex_col().gap(px(6.0));
                    if relays.is_empty() {
                        relay_list = relay_list.child(
                            text("中继延迟：暂无测量结果")
                                .text_size(px(12.0))
                                .text_color(p.text_3),
                        );
                    } else {
                        for (idx, relay) in relays.into_iter().take(6).enumerate() {
                            let label = sanitize_relay_name(&relay.name, idx);
                            let (metric, tone) = match relay.probe {
                                RelayProbeOutcome::Reachable { rtt_ms } => (
                                    if relay.preferred {
                                        format!("{rtt_ms} ms · 优选")
                                    } else {
                                        format!("{rtt_ms} ms")
                                    },
                                    if relay.preferred {
                                        Tone::Green
                                    } else {
                                        Tone::Neutral
                                    },
                                ),
                                RelayProbeOutcome::TimedOut => ("探测超时".to_owned(), Tone::Amber),
                                RelayProbeOutcome::Unreachable => ("不可达".to_owned(), Tone::Red),
                                RelayProbeOutcome::NotProbed => ("未探测".to_owned(), Tone::Neutral),
                            };
                            relay_list = relay_list.child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(text(label).text_size(px(12.0)).text_color(p.text_1))
                                    .child(with_tabular_nums(badge(metric, tone, p))),
                            );
                        }
                    }

                    let export_text = netcheck_redacted_export(&report);
                    let copy_text = export_text.clone();
                    let detail_text = export_text;

                    Some(
                        view()
                            .flex_col()
                            .gap(px(10.0))
                            .px(px(14.0))
                            .py(px(12.0))
                            .border_t_1()
                            .border_t_color(p.border)
                            .child(metrics_grid)
                            .child(relay_list)
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(dynamic(move || {
                                        let is_open = expanded.get();
                                        skin_btn_xs(
                                            skin,
                                            if is_open { "收起详情" } else { "展开详情" },
                                            ButtonVariant::Soft,
                                            p,
                                            move || expanded.set(!expanded.get_untracked()),
                                        )
                                    }))
                                    .child(skin_btn_xs(
                                        skin,
                                        "复制脱敏详情",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            let _ = set_clipboard_text(copy_text.clone());
                                            ui.show_toast("已复制脱敏网络体检详情".to_owned());
                                        },
                                    )),
                            )
                            .child(when(
                                move || expanded.get(),
                                move || {
                                    view()
                                        .p(px(10.0))
                                        .rounded(px(6.0))
                                        .bg(p.bg_well)
                                        .border_1()
                                        .border_color(p.border)
                                        .child(
                                            tabular_text(detail_text.clone())
                                                .text_size(px(11.5))
                                                .line_height(LineHeight::Multiple(1.5))
                                                .text_color(p.text_2),
                                        )
                                },
                            )),
                    )
                })),
        )
        .into_element()
}

fn diag_peer_links_section(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        let selected_peer = signal(ui.diag_focus_peer.get_untracked());
        let peers = computed(move || {
            ui.state.with(|s| {
                s.devices
                    .iter()
                    .filter(|d| !d.own)
                    .map(|d| (d.id.clone(), crate::devices_v3::device_name(d)))
                    .collect::<Vec<_>>()
            })
        });

        view()
            .flex_col()
            .gap(px(8.0))
            .child(section_block_header("设备链路、持续 Ping 与 4 模式测速", p))
            .child(dynamic(move || {
                let list = peers.get();
                if list.is_empty() {
                    return inline_note("当前网络还没有其他已准入成员设备。", Tone::Neutral, p)
                        .into_element();
                }
                let active = selected_peer.get();
                let mut pills = view().flex_row().flex_wrap().items_center().gap(px(6.0));
                pills = pills.child(peer_filter_pill(
                    skin,
                    "全部设备",
                    active.is_none(),
                    move || selected_peer.set(None),
                    p,
                ));
                for (id, name) in &list {
                    let is_active = active.as_deref() == Some(id.as_str());
                    let id_clone = id.clone();
                    pills = pills.child(peer_filter_pill(
                        skin,
                        name,
                        is_active,
                        move || selected_peer.set(Some(id_clone.clone())),
                        p,
                    ));
                }

                let mut body = view().flex_col().gap(px(10.0)).child(pills);
                match active {
                    Some(peer_id) => {
                        body = body.child(crate::links::peer_links_view(ui, peer_id));
                    }
                    None => {
                        for (id, _) in list {
                            body = body.child(crate::links::peer_links_view(ui, id));
                        }
                    }
                }
                body.into_element()
            }))
            .into_element()
    }

    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = (ui, skin);
        inline_note("当前平台宿主未开放实时链路探测与 4 模式测速。", Tone::Neutral, p).into_element()
    }
}

fn peer_filter_pill(
    skin: PlatformSkin,
    label: &str,
    active: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label = label.to_owned();
    let (h, radius) = match skin {
        PlatformSkin::FluentWin11 => (32.0, 4.0),
        PlatformSkin::Material3Android => (48.0, 999.0),
        PlatformSkin::AppleDesktop => (28.0, 999.0),
    };
    button()
        .accessibility_label(Some(SharedString::from(label.clone())))
        .h(px(h))
        .px(px(12.0))
        .rounded(px(radius))
        .border_1()
        .border_color(if active { p.accent_border } else { p.border })
        .bg(if active { p.accent_soft } else { p.bg_card })
        .items_center()
        .justify_center()
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { p.accent } else { p.text_2 }),
        )
        .into_element()
}

// ===========================================================================
// 3. Add Device Sheet (`render_add_device_sheet`)
// ===========================================================================

/// Single-layer Add Device overlay with 3 subpages (`Root`, `Deliver`, `MoreInvites`),
/// routed across Fluent 2 ContentDialog, Material 3 BottomSheet, and Apple Sheet.
pub(crate) fn render_add_device_sheet(
    ui: Ui,
    page: AddDeviceSheetPage,
    qr: QrCallbacks,
    p: UiPalette,
) -> AnyElement {
    let skin = ui.skin();
    let title = match page {
        AddDeviceSheetPage::Root => "添加设备",
        AddDeviceSheetPage::Deliver => "粘贴配对链接",
        AddDeviceSheetPage::MoreInvites => "入网码与临时访客",
    };

    let body = match page {
        AddDeviceSheetPage::Root => add_device_root(ui, skin, qr, p),
        AddDeviceSheetPage::Deliver => add_device_deliver(ui, skin, qr, p),
        AddDeviceSheetPage::MoreInvites => add_device_more_invites(ui, skin, p),
    };

    match skin {
        PlatformSkin::FluentWin11 => {
            let mut footer = view()
                .flex_row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(px(8.0));
            if page != AddDeviceSheetPage::Root {
                footer = footer.child(skin_btn_sm(
                    skin,
                    "返回添加设备",
                    ButtonVariant::Secondary,
                    p,
                    move || ui.overlay.set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root))),
                ));
            } else {
                footer = footer.child(view());
            }
            footer = footer.child(skin_btn_sm(
                skin,
                "关闭",
                ButtonVariant::Primary,
                p,
                move || ui.close_overlay(),
            ));
            fluent_content_dialog(&p, title, body, footer.into_element(), move || {
                ui.close_overlay();
            })
        }
        PlatformSkin::Material3Android => {
            let content = if page != AddDeviceSheetPage::Root {
                view()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("返回添加设备")))
                            .self_start()
                            .h(px(48.0))
                            .px(px(14.0))
                            .rounded_full()
                            .bg(p.bg_subtle)
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(p.bg_hover))
                            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                            .on_press(move || {
                                ui.overlay
                                    .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)));
                            })
                            .child(
                                text("← 返回添加设备")
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.accent),
                            ),
                    )
                    .child(body)
                    .into_element()
            } else {
                body
            };
            m3_bottom_sheet_with_cancel(
                &p,
                Some(title.to_owned()),
                content,
                move || {
                    if ui
                        .overlay
                        .with_untracked(|o| *o == Some(Overlay::AddDevice(page)))
                    {
                        ui.close_overlay();
                    }
                },
                move || {
                    if !ui
                        .overlay
                        .with_untracked(|o| *o == Some(Overlay::AddDevice(page)))
                    {
                        return;
                    }
                    if page != AddDeviceSheetPage::Root {
                        ui.overlay
                            .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)));
                    } else {
                        ui.close_overlay();
                    }
                },
            )
        }
        PlatformSkin::AppleDesktop => {
            let back: Option<(String, Rc<dyn Fn()>)> = match page {
                AddDeviceSheetPage::Root => None,
                _ => Some((
                    "添加设备".to_owned(),
                    Rc::new(move || {
                        ui.overlay
                            .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)))
                    }),
                )),
            };
            apple_sheet(title, 480.0, back, move || ui.close_overlay(), p)
                .child(body)
                .into_element()
        }
    }
}

fn can_approve(snapshot: &Snapshot) -> bool {
    snapshot.administrator
        && !matches!(
            snapshot.service_access_tier,
            Some(LocalApiAccessTier::ReadOnly)
        )
}

fn add_device_root(ui: Ui, skin: PlatformSkin, qr: QrCallbacks, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let admin = computed(move || state.with(can_approve));
    let requests = computed(move || {
        state.with(|s| {
            if can_approve(s) {
                s.requests.clone()
            } else {
                Vec::new()
            }
        })
    });
    let invite_code = computed(move || {
        state.with(|s| {
            if can_approve(s) {
                Some(s.code.clone())
            } else {
                None
            }
        })
    });
    let copied_invite = signal(None::<Result<(), &'static str>>);

    // Inline collapsible one-time precode (15 min, 1 use)
    let precode_open = signal(false);
    let copied_precode = signal(None::<(miocube_types::DigestId, Result<(), &'static str>)>);
    let active_precode = computed(move || {
        if !precode_open.get() {
            return None;
        }
        ui.cached_one_shot_secret(Some(OneShotSecretKind::Precode))
    });

    let active_counts = computed(move || {
        let now = now_ms();
        state.with(|s| {
            let precodes = s
                .precodes
                .as_ref()
                .map(|list| {
                    list.iter()
                        .filter(|c| c.state == PrecodeState::Active && c.expires_at_unix_ms > now)
                        .count()
                })
                .unwrap_or(0);
            let guests = s
                .host_features
                .as_ref()
                .and_then(|f| f.guests.as_ref())
                .map(|list| {
                    list.iter()
                        .filter(|g| !g.ended && g.expires_at_unix_ms > now)
                        .count()
                })
                .unwrap_or(0);
            (precodes, guests)
        })
    });

    // Section 1: Pending requests in-place approval
    let pending_section = when(
        move || !requests.with(Vec::is_empty),
        move || {
            view()
                .flex_col()
                .gap(px(6.0))
                .child(
                    tabular_text(move || format!("待你批准（{}）", requests.with(Vec::len)))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(
                    skin_card(skin, p)
                        .border_color(p.accent_border)
                        .child(each(
                            requests,
                            |req| (req.applicant.clone(), req.id.clone()),
                            move |req, index| {
                                let applicant = req.with_untracked(|r| r.applicant.clone());
                                let req_id = req.with_untracked(|r| r.id.clone());
                                let name = req.with_untracked(|r| {
                                    r.display_name
                                        .clone()
                                        .unwrap_or_else(|| short_node_id(&r.applicant))
                                });
                                let short = short_node_id(&applicant);
                                let a_reject = applicant.clone();
                                let id_reject = req_id.clone();
                                let a_approve = applicant.clone();
                                let id_approve = req_id.clone();
                                skin_list_row(skin, p, index.get_untracked() > 0)
                                    .child(
                                        view()
                                            .flex_col()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .gap(px(1.0))
                                            .child(
                                                text(name)
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_1),
                                            )
                                            .child(
                                                tabular_text(format!("节点 {short}"))
                                                    .font_family("Consolas, monospace")
                                                    .text_size(px(11.0))
                                                    .text_color(p.text_3),
                                            ),
                                    )
                                    .child(
                                        button_row()
                                            .child(skin_btn_xs(
                                                skin,
                                                "拒绝",
                                                ButtonVariant::Secondary,
                                                p,
                                                move || {
                                                    ui.send(Action::Decide(
                                                        a_reject.clone(),
                                                        id_reject.clone(),
                                                        false,
                                                    ));
                                                },
                                            ))
                                            .child(skin_btn_xs(
                                                skin,
                                                "批准",
                                                ButtonVariant::Primary,
                                                p,
                                                move || {
                                                    ui.send(Action::Decide(
                                                        a_approve.clone(),
                                                        id_approve.clone(),
                                                        true,
                                                    ));
                                                },
                                            )),
                                    )
                            },
                        )),
                )
        },
    );

    // Section 2: Direct invitation QR card + collapsible 15-min one-shot precode
    let qr_card = skin_card(skin, p)
        .child(
            view()
                .flex_col()
                .items_center()
                .gap(px(12.0))
                .p(px(16.0))
                .child(
                    text("用新设备扫码或粘贴邀请链接加入")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(dynamic(move || match invite_code.get() {
                    None => {
                        let is_readonly_admin = state.with(|s| {
                            s.administrator
                                && matches!(
                                    s.service_access_tier,
                                    Some(LocalApiAccessTier::ReadOnly)
                                )
                        });
                        if is_readonly_admin {
                            inline_note(
                                "本机是管理员，但当前 Windows 会话处于只读模式。请先运行 `whoami /user` 查看当前账户 SID，再在管理员命令行执行 `miocube set --operator <当前账户 SID>` 后签发邀请。",
                                Tone::Amber,
                                p,
                            )
                            .into_element()
                        } else {
                            inline_note(
                                "只有管理员设备可以签发入网邀请。请在管理员设备上添加新设备。",
                                Tone::Blue,
                                p,
                            )
                            .into_element()
                        }
                    }
                    Some(code) if code.is_empty() => view()
                        .flex_col()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            text("正在准备邀请二维码…")
                                .text_size(px(12.5))
                                .text_color(p.text_2),
                        )
                        .child(skin_btn_sm(
                            skin,
                            "生成邀请二维码",
                            ButtonVariant::Primary,
                            p,
                            move || ui.send(Action::Invite),
                        ))
                        .into_element(),
                    Some(code) => {
                        let rendered = qr.image.and_then(|render| render(&code));
                        let shareable = LocalApiSecret::from(code);
                        view()
                            .flex_col()
                            .items_center()
                            .gap(px(10.0))
                            .child(rendered.map(|src| {
                                view()
                                    .p(px(14.0))
                                    .rounded(px(12.0))
                                    // High-contrast white quiet-zone for QR scannability in light & dark modes.
                                    .bg(qr_quiet_zone_bg())
                                    .border_1()
                                    .border_color(p.border_strong)
                                    .child(
                                        image(src)
                                            .w(px(188.0))
                                            .aspect_ratio(1.0)
                                            .label("设备邀请二维码"),
                                    )
                            }))
                            .child(dynamic(move || {
                                let shareable = shareable.clone();
                                skin_btn_sm(
                                    skin,
                                    if copied_invite.get() == Some(Ok(())) {
                                        "已复制链接"
                                    } else {
                                        "复制邀请链接"
                                    },
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        let res = copy_local_only_secret(shareable.as_str());
                                        if res.is_ok() {
                                            ui.show_toast("已复制邀请链接".to_owned());
                                        }
                                        copied_invite.set(Some(res));
                                    },
                                )
                            }))
                            .child(dynamic(move || {
                                copied_invite
                                    .get()
                                    .and_then(Result::err)
                                    .map(|err| inline_note(err, Tone::Red, p))
                            }))
                            .into_element()
                    }
                })),
        )
        // Collapsible one-shot precode for unattended devices
        .child(when(
            move || admin.get() && state.with(|s| s.precodes.is_some()),
            move || {
                view()
                    .flex_col()
                    .border_t_1()
                    .border_t_color(p.border)
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(
                                "无值守设备：改用一次性免审批入网码",
                            )))
                            .w_full()
                            .min_h(px(if skin == PlatformSkin::Material3Android {
                                48.0
                            } else {
                                40.0
                            }))
                            .px(px(14.0))
                            .py(px(10.0))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .bg(Color::TRANSPARENT)
                            .hover(|s| s.bg(p.bg_hover))
                            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                            .on_press(move || {
                                let next = !precode_open.get_untracked();
                                precode_open.set(next);
                                copied_precode.set(None);
                                if next {
                                    ui.clear_one_shot_secret();
                                    ui.send(Action::CreatePrecode {
                                        note: None,
                                        ttl_secs: 900,
                                        max_uses: 1,
                                    });
                                } else {
                                    ui.clear_one_shot_secret();
                                }
                            })
                            .child(
                                text("无值守设备：一次性免审批入网码")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.accent),
                            )
                            .child(icon_view(UiIcon::ChevronDown, 13.0, p.text_3)),
                    )
                    .child(when(
                        move || precode_open.get(),
                        move || {
                            view()
                                .flex_col()
                                .gap(px(8.0))
                                .px(px(14.0))
                                .pb(px(14.0))
                                .child(
                                    tabular_text(
                                        "有效期 15 分钟 · 单次使用，新设备凭此码可直接加入，无需二次批准。",
                                    )
                                    .text_size(px(11.5))
                                    .text_color(p.text_2),
                                )
                                .child(dynamic(move || match active_precode.get() {
                                    None => text("正在生成一次性入网码…")
                                        .text_size(px(12.0))
                                        .text_color(p.text_3)
                                        .into_element(),
                                    Some((id, _, secret)) => {
                                        let copy_secret = secret.clone();
                                        button_row()
                                            .child(dynamic(move || {
                                                let copy_secret = copy_secret.clone();
                                                let is_copied = copied_precode.with(|c| {
                                                    matches!(c, Some((cid, Ok(()))) if *cid == id)
                                                });
                                                skin_btn_xs(
                                                    skin,
                                                    if is_copied {
                                                        "已复制"
                                                    } else {
                                                        "复制入网码"
                                                    },
                                                    ButtonVariant::Primary,
                                                    p,
                                                    move || {
                                                        let res = copy_local_only_secret(
                                                            copy_secret.as_str(),
                                                        );
                                                        if res.is_ok() {
                                                            ui.show_toast(
                                                                "已复制一次性入网码".to_owned(),
                                                            );
                                                        }
                                                        copied_precode.set(Some((id, res)));
                                                    },
                                                )
                                            }))
                                            .child(skin_btn_xs(
                                                skin,
                                                "换一个",
                                                ButtonVariant::Secondary,
                                                p,
                                                move || {
                                                    copied_precode.set(None);
                                                    ui.clear_one_shot_secret();
                                                    ui.send(Action::CreatePrecode {
                                                        note: None,
                                                        ttl_secs: 900,
                                                        max_uses: 1,
                                                    });
                                                },
                                            ))
                                            .into_element()
                                    }
                                }))
                                .child(dynamic(move || {
                                    let current_id = active_precode.with(|v| v.as_ref().map(|e| e.0));
                                    copied_precode.get().and_then(|(cid, res)| {
                                        (current_id == Some(cid))
                                            .then(|| res.err().map(|err| inline_note(err, Tone::Red, p)))
                                            .flatten()
                                    })
                                }))
                        },
                    ))
            },
        ));

    // Section 3: Two subpage navigation rows (Deliver & MoreInvites)
    let subpage_card = skin_card(skin, p)
        .child(
            button()
                .accessibility_label(Some(SharedString::from("扫描或粘贴新设备的配对链接")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || {
                    ui.overlay
                        .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Deliver)));
                })
                .child(
                    skin_list_row(skin, p, false)
                        .w_full()
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    text("扫描或粘贴新设备的配对链接")
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("新设备展示配对二维码时，由本机主动送达邀请")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(skin_chevron(skin, p)),
                ),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from("入网码与临时访客管理")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || {
                    ui.overlay
                        .set(Some(Overlay::AddDevice(AddDeviceSheetPage::MoreInvites)));
                })
                .child(
                    skin_list_row(skin, p, true)
                        .w_full()
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    text("入网码与临时访客管理")
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("管理多次免审批入网码与单服务临时访客链接")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    tabular_text(move || {
                                        let (pc, gs) = active_counts.get();
                                        if pc == 0 && gs == 0 {
                                            "无有效凭证".to_owned()
                                        } else {
                                            format!("{pc} 码 · {gs} 访客")
                                        }
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_3),
                                )
                                .child(skin_chevron(skin, p)),
                        ),
                ),
        );

    view()
        .flex_col()
        .gap(px(12.0))
        .child(pending_section)
        .child(qr_card)
        .child(subpage_card)
        .into_element()
}

fn add_device_deliver(ui: Ui, skin: PlatformSkin, qr: QrCallbacks, p: UiPalette) -> AnyElement {
    const DELIVER_SUCCESS_MSG: &str = "已把邀请发给该设备，等待加入申请。";

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum DeliverState {
        Idle,
        Sending {
            saw_clear: bool,
            base_error: Option<String>,
        },
        Delivered,
    }

    let draft = signal(String::new());
    let error = signal(String::new());
    let deliver_state = signal(DeliverState::Idle);

    effect(move || {
        draft.with(|_| ());
        error.set(String::new());
    });

    // Observe async delivery completion/failure instead of assuming success on submit.
    effect(move || {
        let local_msg = ui.message.get();
        let (snap_msg, snap_err) = ui.state.with(|s| {
            let err = s
                .last_error
                .as_ref()
                .or(s.service_last_error.as_ref())
                .map(|e| e.text.clone());
            (s.message.clone(), err)
        });
        let current = deliver_state.get_untracked();
        if let DeliverState::Sending {
            saw_clear,
            base_error,
        } = current
        {
            if !local_msg.is_empty() {
                error.set(local_msg);
                deliver_state.set(DeliverState::Idle);
            } else if snap_err.is_some() && snap_err != base_error {
                if let Some(err_text) = snap_err {
                    error.set(crate::sanitize_diagnostic_text(&err_text));
                }
                deliver_state.set(DeliverState::Idle);
            } else if snap_msg == DELIVER_SUCCESS_MSG && saw_clear {
                deliver_state.set(DeliverState::Delivered);
            } else if snap_msg != DELIVER_SUCCESS_MSG && !saw_clear {
                deliver_state.set(DeliverState::Sending {
                    saw_clear: true,
                    base_error,
                });
            }
        }
    });

    let input_h = match skin {
        PlatformSkin::Material3Android => 48.0,
        PlatformSkin::FluentWin11 => 34.0,
        PlatformSkin::AppleDesktop => 36.0,
    };
    let input_radius = match skin {
        PlatformSkin::FluentWin11 => 4.0,
        PlatformSkin::Material3Android => 12.0,
        PlatformSkin::AppleDesktop => 8.0,
    };

    dynamic(move || {
        let current_state = deliver_state.get();
        if current_state == DeliverState::Delivered {
            return skin_card(skin, p)
                .child(
                    view()
                        .flex_col()
                        .items_center()
                        .gap(px(12.0))
                        .p(px(22.0))
                        .child(
                            view()
                                .size(px(44.0))
                                .rounded(px(14.0))
                                .bg(p.green_soft)
                                .items_center()
                                .justify_center()
                                .child(icon_view(UiIcon::Check, 22.0, p.green)),
                        )
                        .child(
                            text("已向新设备发送邀请")
                                .text_size(px(15.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("新设备收到邀请后会发起入网请求；如需批准，返回上一页即可一键通过。")
                                .text_size(px(12.5))
                                .text_color(p.text_2),
                        )
                        .child(
                            button_row()
                                .child(skin_btn_sm(
                                    skin,
                                    "继续粘贴其他设备",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        draft.set(String::new());
                                        error.set(String::new());
                                        deliver_state.set(DeliverState::Idle);
                                    },
                                ))
                                .child(skin_btn_sm(
                                    skin,
                                    "返回添加设备",
                                    ButtonVariant::Primary,
                                    p,
                                    move || {
                                        ui.overlay.set(Some(Overlay::AddDevice(
                                            AddDeviceSheetPage::Root,
                                        )));
                                    },
                                )),
                        ),
                )
                .into_element();
        }

        skin_card(skin, p)
            .child(
                view()
                    .flex_col()
                    .gap(px(12.0))
                    .p(px(16.0))
                    .child(
                        text("在新设备打开「加入已有网络」后，读取其配对二维码或粘贴配对链接，由本机主动送达邀请。")
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    )
                    .child(
                        button_row()
                            .child(qr.decode.map(|decode| {
                                load_qr_button(draft, error, decode, "miocube://pair/", p)
                            }))
                            .child(camera_button(error, p))
                            .child(skin_btn_sm(
                                skin,
                                "从剪贴板粘贴",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    spawn(async move {
                                        let value = clipboard_text().await;
                                        let link = received_link(&value);
                                        let _ = draft.try_set(link);
                                    });
                                },
                            )),
                    )
                    .child(
                        input()
                            .w_full()
                            .h(px(input_h))
                            .px(px(10.0))
                            .rounded(px(input_radius))
                            .border_1()
                            .border_color(p.border_strong)
                            .bg(p.bg_well)
                            .text_color(p.text_1)
                            .focus(|s| s.border_color(p.accent))
                            .label("配对链接")
                            .placeholder("粘贴 miocube://pair/… 配对链接")
                            .value(move || draft.get())
                            .on_change(move |v: &str| draft.set(v.to_owned())),
                    )
                    .child(dynamic(move || {
                        let msg = error.get();
                        (!msg.is_empty()).then(|| inline_note(msg, Tone::Red, p))
                    }))
                    .child(dynamic(move || {
                        let sending = matches!(deliver_state.get(), DeliverState::Sending { .. });
                        let ready = !sending && !draft.with(|v| v.trim().is_empty());
                        skin_btn_primary(
                            skin,
                            if sending { "正在发送邀请…" } else { "发送邀请" },
                            ButtonVariant::Primary,
                            ready,
                            move || {
                                let code = received_link(&draft.get_untracked());
                                let valid_pair = code
                                    .strip_prefix("miocube://pair/")
                                    .is_some_and(|payload| !payload.trim().is_empty());
                                if !valid_pair {
                                    error.set(
                                        "请粘贴以 miocube://pair/ 开头的有效配对链接。".to_owned(),
                                    );
                                    return;
                                }
                                let (saw_clear, base_error) = ui.state.with_untracked(|s| {
                                    let err = s
                                        .last_error
                                        .as_ref()
                                        .or(s.service_last_error.as_ref())
                                        .map(|e| e.text.clone());
                                    (s.message != DELIVER_SUCCESS_MSG, err)
                                });
                                error.set(String::new());
                                deliver_state.set(DeliverState::Sending {
                                    saw_clear,
                                    base_error,
                                });
                                ui.send(Action::Deliver(code));
                            },
                            p,
                        )
                        .w_full()
                    })),
            )
            .into_element()
    })
}

fn add_device_more_invites(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let now = signal(now_ms());
    set_interval(Duration::from_secs(30), move || now.set(now_ms()));

    let input_h = match skin {
        PlatformSkin::Material3Android => 48.0,
        PlatformSkin::FluentWin11 => 34.0,
        PlatformSkin::AppleDesktop => 34.0,
    };
    let input_radius = match skin {
        PlatformSkin::FluentWin11 => 4.0,
        PlatformSkin::Material3Android => 12.0,
        PlatformSkin::AppleDesktop => 8.0,
    };

    // Inline one-shot receipt banner (zero nested modal!)
    let receipt_banner = one_shot_inline_banner(ui, skin, p);

    // Part 1: Precodes
    let precode_form_open = signal(false);
    let precode_note = signal(String::new());
    let precode_ttl = signal(3_600_u64);
    let precode_uses = signal(1_u32);

    let can_create_precode =
        computed(move || state.with(|s| can_approve(s) && s.precodes.is_some()));
    let precodes = computed(move || {
        state.with(|s| s.precodes.as_ref().map(|v| (**v).clone()).unwrap_or_default())
    });
    let own_id = computed(move || {
        state.with(|s| s.devices.iter().find(|d| d.own).map(|d| d.id.clone()))
    });

    let precodes_section = view()
        .flex_col()
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    tabular_text(move || format!("免审批入网码（{}）", precodes.with(Vec::len)))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_3),
                )
                .child(when(can_create_precode, move || {
                    dynamic(move || {
                        skin_btn_xs(
                            skin,
                            if precode_form_open.get() {
                                "收起"
                            } else {
                                "新建入网码"
                            },
                            if precode_form_open.get() {
                                ButtonVariant::Ghost
                            } else {
                                ButtonVariant::Secondary
                            },
                            p,
                            move || precode_form_open.set(!precode_form_open.get_untracked()),
                        )
                    })
                })),
        )
        .child(when(
            move || precode_form_open.get(),
            move || {
                skin_card(skin, p).child(
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(14.0))
                        .child(
                            input()
                                .w_full()
                                .h(px(input_h))
                                .px(px(10.0))
                                .rounded(px(input_radius))
                                .border_1()
                                .border_color(p.border_strong)
                                .bg(p.bg_well)
                                .text_color(p.text_1)
                                .label("入网码备注")
                                .placeholder("备注（可选，例如：办公室台式机）")
                                .value(move || precode_note.get())
                                .on_change(move |v: &str| precode_note.set(v.to_owned())),
                        )
                        .child(dynamic(move || {
                            skin_seg_bar(skin, p)
                                .child(skin_seg_item(
                                    skin,
                                    "15 分钟",
                                    precode_ttl.get() == 900,
                                    move || precode_ttl.set(900),
                                    p,
                                ))
                                .child(skin_seg_item(
                                    skin,
                                    "1 小时",
                                    precode_ttl.get() == 3_600,
                                    move || precode_ttl.set(3_600),
                                    p,
                                ))
                                .child(skin_seg_item(
                                    skin,
                                    "24 小时",
                                    precode_ttl.get() == 86_400,
                                    move || precode_ttl.set(86_400),
                                    p,
                                ))
                        }))
                        .child(dynamic(move || {
                            skin_seg_bar(skin, p)
                                .child(skin_seg_item(
                                    skin,
                                    "单次使用",
                                    precode_uses.get() == 1,
                                    move || precode_uses.set(1),
                                    p,
                                ))
                                .child(skin_seg_item(
                                    skin,
                                    "限用 5 次",
                                    precode_uses.get() == 5,
                                    move || precode_uses.set(5),
                                    p,
                                ))
                        }))
                        .child(
                            button_row()
                                .child(skin_btn_sm(
                                    skin,
                                    "生成入网码",
                                    ButtonVariant::Primary,
                                    p,
                                    move || {
                                        let note = precode_note.get_untracked().trim().to_owned();
                                        ui.send(Action::CreatePrecode {
                                            note: (!note.is_empty()).then_some(note),
                                            ttl_secs: precode_ttl.get_untracked(),
                                            max_uses: precode_uses.get_untracked(),
                                        });
                                        precode_note.set(String::new());
                                        precode_form_open.set(false);
                                    },
                                ))
                                .child(skin_btn_sm(
                                    skin,
                                    "取消",
                                    ButtonVariant::Ghost,
                                    p,
                                    move || precode_form_open.set(false),
                                )),
                        ),
                )
            },
        ))
        .child(
            when(
                move || precodes.with(Vec::is_empty),
                move || {
                    skin_card(skin, p).child(
                        view().p(px(14.0)).child(
                            text("暂无免审批入网码。")
                                .text_size(px(12.5))
                                .text_color(p.text_3),
                        ),
                    )
                },
            )
            .otherwise(move || {
                skin_card(skin, p).child(each(
                    precodes,
                    |c| c.id,
                    move |code, index| {
                        dynamic(move || {
                            let c = code.get();
                            let latest = now.get();
                            let status = match c.state {
                                PrecodeState::Active if c.expires_at_unix_ms <= latest => {
                                    PrecodeState::Expired
                                }
                                other => other,
                            };
                            let (status_label, status_tone) = match status {
                                PrecodeState::Active => ("生效中", Tone::Green),
                                PrecodeState::Revoked => ("已撤销", Tone::Red),
                                PrecodeState::Expired => ("已过期", Tone::Neutral),
                                PrecodeState::Exhausted => ("已用尽", Tone::Neutral),
                                PrecodeState::Stopped => ("已停用", Tone::Amber),
                            };
                            let uses = match (c.count_trusted, c.saved_uses, c.max_uses) {
                                (true, Some(used), Some(max)) => format!("已用 {used}/{max} 次"),
                                (true, Some(used), None) => format!("已用 {used} 次"),
                                _ => "用量待确认".to_owned(),
                            };
                            let redeemer = c.redeemer.to_string();
                            let can_revoke = status == PrecodeState::Active
                                && own_id.with(|id| id.as_ref() == Some(&redeemer))
                                && state.with(can_approve);
                            let id = c.id;
                            skin_list_row(skin, p, index.get_untracked() > 0)
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(3.0))
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    text(
                                                        c.note
                                                            .clone()
                                                            .unwrap_or_else(|| {
                                                                masked_id(&id.to_string())
                                                            }),
                                                    )
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text_1),
                                                )
                                                .child(badge(status_label, status_tone, p)),
                                        )
                                        .child(
                                            tabular_text(format!(
                                                "{uses} · {}",
                                                remaining_label(c.expires_at_unix_ms, latest)
                                            ))
                                            .text_size(px(11.5))
                                            .text_color(p.text_2),
                                        ),
                                )
                                .child(can_revoke.then(|| {
                                    skin_btn_xs(
                                        skin,
                                        "撤销",
                                        ButtonVariant::Danger,
                                        p,
                                        move || {
                                            ui.send(Action::RevokePrecode { id });
                                        },
                                    )
                                }))
                        })
                    },
                ))
            }),
        );

    // Part 2: Temporary Guest Credentials (inline top creation form + list)
    let guest_alias = signal(String::new());
    let guest_service = signal(None::<AclService>);
    let guest_ttl = signal(3_600_u64);

    let available_guest_services = computed(move || {
        let dev_enabled = ui.dev_lens_enabled.get();
        state.with(|s| {
            s.host_features
                .as_ref()
                .map(|f| guest_services(f, dev_enabled))
                .unwrap_or_default()
        })
    });
    let can_create_guest = computed(move || state.with(can_approve));
    let guests = computed(move || {
        state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.guests.as_ref())
                .cloned()
                .unwrap_or_default()
        })
    });

    let guests_section = view()
        .flex_col()
        .gap(px(8.0))
        .child(
            tabular_text(move || format!("临时访客凭证（{}）", guests.with(Vec::len)))
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_3),
        )
        // Inline top form (admins only; no nested modal, only real supported `guest_services()`)
        .child(
            when(can_create_guest, move || {
                skin_card(skin, p).child(
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(14.0))
                        .child(dynamic(move || {
                            let choices = available_guest_services.get();
                            if choices.is_empty() {
                                let dev_on = ui.dev_lens_enabled.get();
                                let empty_hint = if dev_on {
                                    "当前没有已开启且支持临时访客的单向服务（文件 / 剪贴板 / 端口转发 / Web / 终端）。"
                                } else {
                                    "当前没有已开启且支持临时访客的单向服务（接收文件 / 通用剪贴板）。"
                                };
                                let action_label = if dev_on {
                                    "前往开启本机服务"
                                } else {
                                    "返回首页开启服务"
                                };
                                return view()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(inline_note(empty_hint, Tone::Neutral, p))
                                    .child(
                                        skin_btn_xs(
                                            skin,
                                            action_label,
                                            ButtonVariant::Secondary,
                                            p,
                                            move || {
                                                if dev_on {
                                                    if matches!(
                                                        skin,
                                                        PlatformSkin::FluentWin11
                                                            | PlatformSkin::Material3Android
                                                    ) {
                                                        ui.overlay.set(None);
                                                        ui.navigate(Route::SettingsPage(
                                                            SettingsSheetPage::LocalServices,
                                                        ));
                                                    } else {
                                                        ui.overlay.set(Some(Overlay::Settings(
                                                            SettingsSheetPage::LocalServices,
                                                        )));
                                                    }
                                                } else {
                                                    ui.overlay.set(None);
                                                    ui.navigate(Route::Devices);
                                                }
                                            },
                                        )
                                        .self_start(),
                                    )
                                    .into_element();
                            }
                            let current = guest_service
                                .get()
                                .filter(|s| choices.contains(s))
                                .or_else(|| choices.first().copied());
                            let mut bar = skin_seg_bar(skin, p);
                            for svc in choices {
                                bar = bar.child(skin_seg_item(
                                    skin,
                                    guest_service_label(svc),
                                    current == Some(svc),
                                    move || guest_service.set(Some(svc)),
                                    p,
                                ));
                            }
                            bar.into_element()
                        }))
                        .child(
                            input()
                                .w_full()
                                .h(px(input_h))
                                .px(px(10.0))
                                .rounded(px(input_radius))
                                .border_1()
                                .border_color(p.border_strong)
                                .bg(p.bg_well)
                                .text_color(p.text_1)
                                .label("访客备注")
                                .placeholder("备注（可选，例如：临时传文件）")
                                .value(move || guest_alias.get())
                                .on_change(move |v: &str| guest_alias.set(v.to_owned())),
                        )
                        .child(dynamic(move || {
                            skin_seg_bar(skin, p)
                                .child(skin_seg_item(
                                    skin,
                                    "1 小时",
                                    guest_ttl.get() == 3_600,
                                    move || guest_ttl.set(3_600),
                                    p,
                                ))
                                .child(skin_seg_item(
                                    skin,
                                    "24 小时",
                                    guest_ttl.get() == 86_400,
                                    move || guest_ttl.set(86_400),
                                    p,
                                ))
                        }))
                        .child(dynamic(move || {
                            let choices = available_guest_services.get();
                            let chosen = guest_service
                                .get()
                                .filter(|s| choices.contains(s))
                                .or_else(|| choices.first().copied());
                            let ttl_label = if guest_ttl.get() == 3_600 {
                                "生成 1 小时访客码"
                            } else {
                                "生成 24 小时访客码"
                            };
                            skin_btn_primary(
                                skin,
                                ttl_label,
                                ButtonVariant::Primary,
                                chosen.is_some(),
                                move || {
                                    if let Some(service) = chosen {
                                        let alias = guest_alias.get_untracked().trim().to_owned();
                                        ui.send(Action::CreateGuest {
                                            alias: (!alias.is_empty()).then_some(alias),
                                            service,
                                            ttl_secs: guest_ttl.get_untracked(),
                                        });
                                        guest_alias.set(String::new());
                                    }
                                },
                                p,
                            )
                            .w_full()
                        })),
                )
            })
            .otherwise(move || {
                skin_card(skin, p).child(
                    view().p(px(14.0)).child(
                        text("仅网络管理员可创建临时访客凭证。")
                            .text_size(px(12.5))
                            .text_color(p.text_3),
                    ),
                )
            }),
        )
        .child(when(
            move || !guests.with(Vec::is_empty),
            move || {
                skin_card(skin, p).child(each(
                    guests,
                    |g| g.id,
                    move |guest, index| {
                        dynamic(move || {
                            let g = guest.get();
                            let latest = now.get();
                            let expired = g.expires_at_unix_ms <= latest;
                            let (status_label, status_tone) = if g.ended {
                                ("已结束", Tone::Neutral)
                            } else if expired {
                                ("已过期", Tone::Neutral)
                            } else if g.active {
                                ("生效中", Tone::Green)
                            } else if g.node.is_none() {
                                ("待绑定", Tone::Blue)
                            } else {
                                ("已绑定", Tone::Amber)
                            };
                            let id = g.id;
                            let expires = g.expires_at_unix_ms;
                            skin_list_row(skin, p, index.get_untracked() > 0)
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(3.0))
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    text(
                                                        g.alias
                                                            .as_deref()
                                                            .unwrap_or("临时访客")
                                                            .to_owned(),
                                                    )
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text_1),
                                                )
                                                .child(badge(status_label, status_tone, p)),
                                        )
                                        .child(
                                            tabular_text(format!(
                                                "{} · {}",
                                                guest_service_label(g.service),
                                                remaining_label(expires, latest)
                                            ))
                                            .text_size(px(11.5))
                                            .text_color(p.text_2),
                                        ),
                                )
                                .child((!expired && !g.ended && state.with(can_approve)).then(|| {
                                    skin_btn_xs(
                                        skin,
                                        "撤销",
                                        ButtonVariant::Danger,
                                        p,
                                        move || {
                                            if now_ms() < expires {
                                                ui.send(Action::RevokeGuest { id });
                                            }
                                        },
                                    )
                                }))
                        })
                    },
                ))
            },
        ));

    view()
        .flex_col()
        .gap(px(14.0))
        .child(receipt_banner)
        .child(precodes_section)
        .child(guests_section)
        .into_element()
}

fn one_shot_inline_banner(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let cached = computed(move || ui.cached_one_shot_secret(None));
    let dismissed_id = signal(None::<miocube_types::DigestId>);
    let copied = signal(None::<(miocube_types::DigestId, Result<(), &'static str>)>);
    dynamic(move || {
        let (id, kind, secret) = cached.get()?;
        if dismissed_id.get() == Some(id) {
            return None;
        }
        let (title, copy_label) = match kind {
            OneShotSecretKind::Precode => ("新入网码已生成", "复制入网码"),
            OneShotSecretKind::Guest => ("临时访客链接已生成", "复制访客链接"),
        };
        let copy_secret = secret.clone();
        Some(
            view()
                .flex_col()
                .gap(px(8.0))
                .p(px(14.0))
                .rounded(px(match skin {
                    PlatformSkin::FluentWin11 => 6.0,
                    PlatformSkin::Material3Android => 18.0,
                    PlatformSkin::AppleDesktop => 14.0,
                }))
                .border_1()
                .border_color(p.accent_border)
                .bg(p.accent_soft)
                .child(
                    text(title)
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    text("完整凭证仅显示一次，请立即复制发送给对应设备。")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                )
                .child(
                    button_row()
                        .child(dynamic(move || {
                            let copy_secret = copy_secret.clone();
                            let is_copied = copied
                                .with(|c| matches!(c, Some((cid, Ok(()))) if *cid == id));
                            skin_btn_xs(
                                skin,
                                if is_copied { "已复制" } else { copy_label },
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    let res = copy_local_only_secret(copy_secret.as_str());
                                    if res.is_ok() {
                                        ui.show_toast("已复制到剪贴板".to_owned());
                                    }
                                    copied.set(Some((id, res)));
                                },
                            )
                        }))
                        .child(skin_btn_xs(
                            skin,
                            "收起",
                            ButtonVariant::Ghost,
                            p,
                            move || {
                                dismissed_id.set(Some(id));
                                copied.set(None);
                                ui.clear_one_shot_secret();
                            },
                        )),
                )
                .child(dynamic(move || {
                    copied.get().and_then(|(cid, res)| {
                        (cid == id)
                            .then(|| res.err().map(|err| inline_note(err, Tone::Red, p)))
                            .flatten()
                    })
                })),
        )
    })
}

fn guest_services(features: &HostFeaturesSnapshot, dev_enabled: bool) -> Vec<AclService> {
    features
        .local_acl
        .as_ref()
        .into_iter()
        .flat_map(|acl| &acl.services)
        .filter(|entry| {
            entry.supported
                && entry.enabled
                && match entry.service {
                    AclService::Files | AclService::Clipboard => true,
                    AclService::TcpForward
                    | AclService::UdpForward
                    | AclService::Web
                    | AclService::Terminal => dev_enabled,
                    _ => false,
                }
        })
        .map(|entry| entry.service)
        .collect()
}

fn guest_service_label(service: AclService) -> &'static str {
    match service {
        AclService::Files => "仅传文件",
        AclService::Clipboard => "剪贴板",
        AclService::TcpForward => "TCP 转发",
        AclService::UdpForward => "UDP 转发",
        AclService::Web => "仅访问网页",
        AclService::Terminal => "终端",
        AclService::DesktopInput => "键鼠共享",
        AclService::DesktopStream => "桌面串流",
        AclService::Notifications => "通知同步",
    }
}

fn masked_id(id: &str) -> String {
    format!("{}…", id.chars().take(6).collect::<String>())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn remaining_label(until: u64, now: u64) -> String {
    let mins = until.saturating_sub(now).div_ceil(60_000);
    match mins {
        0 => "已到期".to_owned(),
        1..=59 => format!("剩余 {mins} 分钟"),
        _ => format!("剩余 {} 小时 {} 分钟", mins / 60, mins % 60),
    }
}

// ===========================================================================
// 4. Floating Live Activity Pill (`render_live_pill`)
// ===========================================================================

/// Whether the bottom-center floating live-activity capsule is currently
/// occupying the lower edge of the window (minimized stream keepalive or
/// active/pending/failed file transfers).
pub(crate) fn live_pill_active(#[allow(unused_variables)] ui: Ui) -> bool {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    let viewing = ui.route.get() != crate::Route::Stream
        && ui.state.with(|s| s.desktop_stream.viewing_peer().is_some());
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    let viewing = false;

    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    let files_visible = ui.state.with(|s| {
        s.files.inbound_offer().is_some()
            || s.files.active_transfer_count() > 0
            || s.files.diagnostic().error.is_some()
    });
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    let files_visible = false;

    viewing || files_visible
}

/// Bottom-center floating dark-charcoal activity capsule:
/// - Minimized desktop stream keepalive (`[回到画面]` `[断开]`)
/// - Inbound file offer in-place `[拒收]` `[接收]`
/// - Active transfer count + speed + expandable queue drawer (`shares::panel`)
/// - Failed file transfer alert + drawer access for continue/verify/clear/abandon
pub(crate) fn render_live_pill(ui: Ui, p: UiPalette) -> AnyElement {
    let drawer_open = signal(false);

    let viewing_peer = computed(move || {
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        {
            let on_stream_route = ui.route.get() == crate::Route::Stream;
            if on_stream_route {
                return None;
            }
            ui.state.with(|s| {
                s.desktop_stream
                    .viewing_peer()
                    .map(|peer| (peer.to_owned(), crate::peer_label(&s.devices, peer)))
            })
        }
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        {
            let _ = ui;
            None::<(String, String)>
        }
    });

    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    let inbound_offer = computed(move || ui.state.with(|s| s.files.inbound_offer()));
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    let inbound_offer = computed(move || None::<crate::devices_v3::InboundFileOffer>);

    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    let file_activity = computed(move || {
        ui.state.with(|s| {
            let active = s.files.active_transfer_count();
            let rate = s.files.active_rate();
            let diag = s.files.diagnostic();
            let err = diag.error.map(|e| e.text);
            (active, rate, err)
        })
    });
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    let file_activity = computed(move || (0usize, 0u64, None::<String>));

    let visible = computed(move || {
        viewing_peer.with(Option::is_some)
            || inbound_offer.with(Option::is_some)
            || {
                let (active, _, ref err) = file_activity.get();
                active > 0 || err.is_some()
            }
            || drawer_open.get()
    });

    let pill_bg = p.terminal_bg;
    let pill_border = p.terminal_border;
    let pill_subtle = p.terminal_border;

    when(visible, move || {
        view()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .mb(px(14.0))
            .max_w(relative(0.94))
            // Expandable transfer queue drawer floating directly above the pill
            .child(when(
                move || drawer_open.get(),
                move || transfer_queue_drawer(ui, drawer_open, p),
            ))
            // Floating dark-charcoal capsule
            .child(
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(16.0))
                    .bg(pill_bg)
                    .border_1()
                    .border_color(pill_border)
                    .shadow([BoxShadow {
                        offset_y: px(12.0),
                        blur: px(32.0),
                        color: elevated_pill_shadow_color(),
                        ..BoxShadow::default()
                    }])
                    // Row A: Minimized desktop stream keepalive
                    .child(dynamic(move || {
                        let (_, peer_name) = viewing_peer.get()?;
                        Some(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(status_dot(Some(Tone::Green), p))
                                        .child(
                                            text(format!("正在查看 {peer_name} 桌面"))
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.toast_text),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(dark_pill_btn(
                                            ui.skin(),
                                            "回到画面",
                                            p.accent,
                                            p.on_accent,
                                            move || {
                                                #[cfg(any(
                                                    windows,
                                                    test,
                                                    not(feature = "host-runtime")
                                                ))]
                                                ui.navigate(crate::Route::Stream);
                                            },
                                        ))
                                        .child(dark_pill_btn(
                                            ui.skin(),
                                            "断开",
                                            pill_subtle,
                                            p.terminal_text,
                                            move || {
                                                #[cfg(any(
                                                    windows,
                                                    test,
                                                    not(feature = "host-runtime")
                                                ))]
                                                ui.send(Action::DesktopStream(
                                                    crate::desktop_stream::Action::Close,
                                                ));
                                            },
                                        )),
                                ),
                        )
                    }))
                    // Row B: Inbound file offer pending approval (in-place accept/reject)
                    .child(dynamic(move || {
                        let offer = inbound_offer.get()?;
                        let peer_name = ui
                            .state
                            .with(|s| crate::peer_label(&s.devices, &offer.peer_id));
                        let size_text = format_bytes(offer.size_bytes);
                        let task_reject = offer.task_id.clone();
                        let task_accept = offer.task_id.clone();
                        Some(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(icon_view(UiIcon::File, 14.0, p.accent))
                                        .child(
                                            tabular_text(format!(
                                                "{peer_name} 发来「{}」({size_text})",
                                                offer.name
                                            ))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.toast_text),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(dark_pill_btn(
                                            ui.skin(),
                                            "拒收",
                                            pill_subtle,
                                            p.terminal_text,
                                            move || {
                                                #[cfg(any(
                                                    windows,
                                                    target_os = "android",
                                                    test,
                                                    not(feature = "host-runtime")
                                                ))]
                                                ui.send(Action::Files(
                                                    crate::shares::Action::Decide {
                                                        task: task_reject.clone(),
                                                        approve: false,
                                                    },
                                                ));
                                                #[cfg(not(any(
                                                    windows,
                                                    target_os = "android",
                                                    test,
                                                    not(feature = "host-runtime")
                                                )))]
                                                let _ = &task_reject;
                                            },
                                        ))
                                        .child(dark_pill_btn(
                                            ui.skin(),
                                            "接收",
                                            p.accent,
                                            p.on_accent,
                                            move || {
                                                #[cfg(any(
                                                    windows,
                                                    target_os = "android",
                                                    test,
                                                    not(feature = "host-runtime")
                                                ))]
                                                ui.send(Action::Files(
                                                    crate::shares::Action::Decide {
                                                        task: task_accept.clone(),
                                                        approve: true,
                                                    },
                                                ));
                                                #[cfg(not(any(
                                                    windows,
                                                    target_os = "android",
                                                    test,
                                                    not(feature = "host-runtime")
                                                )))]
                                                let _ = &task_accept;
                                            },
                                        )),
                                ),
                        )
                    }))
                    // Row C: Active file transfers or transfer failure alert + queue drawer toggle
                    .child(dynamic(move || {
                        let (active, rate, err) = file_activity.get();
                        if active == 0 && err.is_none() && !drawer_open.get() {
                            return None;
                        }
                        let (dot_tone, label) = if active > 0 {
                            let speed = if rate > 0 {
                                #[cfg(any(
                                    windows,
                                    target_os = "android",
                                    test,
                                    not(feature = "host-runtime")
                                ))]
                                {
                                    format!(" · {}", crate::shares::format_rate(rate))
                                }
                                #[cfg(not(any(
                                    windows,
                                    target_os = "android",
                                    test,
                                    not(feature = "host-runtime")
                                )))]
                                {
                                    String::new()
                                }
                            } else {
                                String::new()
                            };
                            (Tone::Blue, format!("正在传输 {active} 个文件{speed}"))
                        } else if let Some(err_text) = err {
                            (Tone::Red, format!("传输异常：{err_text}"))
                        } else {
                            (Tone::Neutral, "文件传输队列".to_owned())
                        };
                        let is_open = drawer_open.get();
                        Some(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(status_dot(Some(dot_tone), p))
                                        .child(
                                            tabular_text(label)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.toast_text),
                                        ),
                                )
                                .child(dark_pill_btn(
                                    ui.skin(),
                                    if is_open {
                                        "收起队列"
                                    } else if active > 0 {
                                        "传输队列"
                                    } else {
                                        "继续 / 清理"
                                    },
                                    if dot_tone == Tone::Red {
                                        p.red
                                    } else {
                                        pill_subtle
                                    },
                                    if dot_tone == Tone::Red {
                                        p.on_red
                                    } else {
                                        p.terminal_text
                                    },
                                    move || drawer_open.set(!is_open),
                                )),
                        )
                    })),
            )
    })
    .into_element()
}

fn transfer_queue_drawer(ui: Ui, drawer_open: Signal<bool>, p: UiPalette) -> AnyElement {
    let body: AnyElement = {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            crate::shares::panel(ui)
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            let _ = ui;
            inline_note("当前宿主未启用本地文件传输队列。", Tone::Neutral, p).into_element()
        }
    };

    view()
        .w(px(520.0))
        .max_w(relative(0.94))
        .max_h(px(420.0))
        .flex_col()
        .rounded(px(16.0))
        .bg(p.bg_elevated)
        .border_1()
        .border_color(p.border_strong)
        .overflow_hidden()
        .shadow([BoxShadow {
            offset_y: px(16.0),
            blur: px(44.0),
            color: fluent_dialog_shadow(p),
            ..BoxShadow::default()
        }])
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .px(px(16.0))
                .py(px(11.0))
                .bg(p.bg_elevated)
                .border_b_1()
                .border_b_color(p.border)
                .child(
                    text("文件传输队列（续传 / 校验 / 清理 / 取消）")
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child({
                            #[cfg(all(
                                not(target_os = "android"),
                                not(target_arch = "wasm32"),
                                any(windows, test, not(feature = "host-runtime"))
                            ))]
                            {
                                let folder_info = computed(move || {
                                    ui.state.with(|s| s.files.receive_folder_info())
                                });
                                let owner = ui.owner;
                                when(
                                    move || folder_info.with(Option::is_some),
                                    move || {
                                        action_button_xs(
                                            "打开目录",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || {
                                                if let Some((_, path)) =
                                                    folder_info.get_untracked()
                                                {
                                                    let target = crate::shell_path(&path);
                                                    owner.run(|| {
                                                        spawn(async move {
                                                            if let Err(err) =
                                                                nsh_core::element::open_path(target)
                                                                    .await
                                                            {
                                                                ui.message.set(format!(
                                                                    "无法打开保存目录：{}",
                                                                    crate::sanitize_diagnostic_text(
                                                                        &err.to_string()
                                                                    )
                                                                ));
                                                            }
                                                        });
                                                    });
                                                }
                                            },
                                        )
                                    },
                                )
                                .into_element()
                            }
                            #[cfg(not(all(
                                not(target_os = "android"),
                                not(target_arch = "wasm32"),
                                any(windows, test, not(feature = "host-runtime"))
                            )))]
                            {
                                view().into_element()
                            }
                        })
                        .child(action_button_xs("收起", ButtonVariant::Ghost, p, move || {
                            drawer_open.set(false);
                        })),
                ),
        )
        .child(
            scroll()
                .min_h(px(0.0))
                .flex_shrink(1.0)
                .child(view().p(px(14.0)).child(body)),
        )
        .into_element()
}

fn dark_pill_btn(
    skin: PlatformSkin,
    label: &'static str,
    bg: Color,
    fg: Color,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    if skin == PlatformSkin::Material3Android {
        return button()
            .accessibility_label(Some(SharedString::from(label)))
            .min_h(px(48.0))
            .bg(Color::TRANSPARENT)
            .items_center()
            .justify_center()
            .on_press(on_press)
            .child(
                view()
                    .h(px(32.0))
                    .px(px(14.0))
                    .rounded_full()
                    .bg(bg)
                    .items_center()
                    .justify_center()
                    .child(
                        text(label)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg),
                    ),
            )
            .into_element();
    }
    button()
        .accessibility_label(Some(SharedString::from(label)))
        .h(px(26.0))
        .px(px(10.0))
        .rounded_full()
        .bg(bg)
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        )
        .into_element()
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if value < MIB {
        format!("{:.1} KB", value / KIB)
    } else if value < GIB {
        format!("{:.2} MB", value / MIB)
    } else {
        format!("{:.2} GB", value / GIB)
    }
}

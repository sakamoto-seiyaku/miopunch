//! Shell-level overlays and floating widgets (v4):
//! - `render_status_popover`: lightweight top-left popover anchored below status pill
//! - `render_diag_sheet`: 620px three-tier self-diagnostics sheet
//! - `render_add_device_sheet`: 480px three-subpage add-device / approval / invites sheet
//! - `render_live_pill`: floating dark-charcoal bottom activity capsule + expandable queue drawer

use std::{
    cell::RefCell,
    collections::BTreeSet,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiSecret};
use nsh_base::button;
use nsh_base::input;
use nsh_core::{
    Color, LineHeight,
    element::{clipboard_string, dynamic, each, set_clipboard, set_interval, when},
    prelude::*,
};

use crate::{
    AddDeviceSheetPage, NotifSheetPage, Overlay, Route, SettingsSheetPage, Ui,
    diag_slots::{
        DiagActionKind, DiagStepRow, DiagStepTone, evaluate_global_checkup, evaluate_peer_checkup,
        evaluate_topbar_health,
    },
    diagnostics::{self, Summary},
    node::{
        AclService, Action, HostFeaturesSnapshot, NetcheckState, OneShotSecretKind, PrecodeState,
        Snapshot,
    },
    onboarding_v3::{QrCallbacks, camera_button, load_qr_button, received_link},
    recovery_v3::button_row,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs,
        apple_group_card, apple_list_row, apple_seg_bar, apple_seg_item, apple_sheet, badge,
        copy_local_only_secret, inline_note, section_block_header, short_node_id, status_dot,
    },
};
#[cfg(windows)]
use crate::node::RuntimeMode;

// ===========================================================================
// 1. Status Popover (`render_status_popover`)
// ===========================================================================

/// Transparent click-away scrim + 310px top-left floating popover card.
pub(crate) fn render_status_popover(ui: Ui, p: UiPalette) -> AnyElement {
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

    let popover_radius = match ui.skin() {
        crate::theme_v4::PlatformSkin::FluentWin11 => 8.0,
        crate::theme_v4::PlatformSkin::AppleDesktop => 14.0,
        crate::theme_v4::PlatformSkin::Material3Android => 16.0,
    };
    let popover_shadow = if p.is_dark() {
        Color::rgba(0, 0, 0, 140)
    } else {
        Color::rgba(15, 23, 42, 48)
    };

    let popover_card = view()
        .absolute()
        .top(px(56.0))
        .left(px(16.0))
        .w(px(310.0))
        .max_w(relative(0.92))
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(popover_radius))
        .bg(p.bg_canvas)
        .border_1()
        .border_color(p.border_strong)
        .shadow([BoxShadow {
            offset_y: px(16.0),
            blur: px(40.0),
            color: popover_shadow,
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
                            text(move || topbar_health.with(|h| h.popover_headline.clone()))
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        )
                        .child(dynamic(move || {
                            let sub = topbar_health.with(|h| h.popover_subline.clone());
                            (!sub.is_empty()).then(|| {
                                text(sub)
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
            action_button(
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
    let mut action_card = apple_group_card(p)
        // Row 1: Connection health check -> Diag Sheet
        .child(
            button()
                .accessibility_label(Some(SharedString::from("连接体检")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.open_diag(None);
                })
                .child(
                    apple_list_row(p, false)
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
                        .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                ),
        )
        // Row 2: Pause / Resume all sync
        .child(
            apple_list_row(p, true)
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
                        action_button_xs("恢复同步", ButtonVariant::Primary, p, move || {
                            ui.send(Action::ResumeNetwork);
                        })
                    } else {
                        action_button_xs("暂停同步", ButtonVariant::Secondary, p, move || {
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
            apple_list_row(p, true)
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
                .child(action_button_xs(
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
        .child(popover_card)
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

fn render_diag_steps_card(steps: [DiagStepRow; 3], p: UiPalette) -> View {
    let mut card = apple_group_card(p);
    for (idx, step) in steps.into_iter().enumerate() {
        let detail_color = match step.tone {
            DiagStepTone::Red => p.red_ink,
            DiagStepTone::Amber => p.amber_ink,
            DiagStepTone::BlueInfo => p.note_blue_ink,
            DiagStepTone::Green => p.text_2,
            DiagStepTone::Muted => p.text_3,
        };
        card = card.child(
            apple_list_row(p, idx > 0)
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
                            text(step.detail)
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

fn execute_diag_action(ui: Ui, summary: Memo<Summary>, kind: DiagActionKind) {
    match kind {
        DiagActionKind::RunNetcheck => {
            ui.send(Action::RunNetcheck);
        }
        DiagActionKind::PingPeer(peer_id) => {
            let _ = trigger_peer_probe(ui, &peer_id);
            ui.send(Action::RunNetcheck);
        }
        DiagActionKind::DismissSlowPeer(peer_id) => {
            ui.dismiss_slow_peer(peer_id);
            ui.close_overlay();
        }
        DiagActionKind::CopySummary => {
            set_clipboard(summary.with_untracked(Summary::to_clipboard_text));
            ui.show_toast("已复制排障摘要".to_owned());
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
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            {
                ui.send(Action::MemberDataRelayEnabled(true));
            }
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            {
                ui.send(Action::RunNetcheck);
            }
        }
    }
}

/// 620px dual-perspective (Single-Peer / Global) minimalist self-diagnostics sheet.
pub(crate) fn render_diag_sheet(ui: Ui, p: UiPalette) -> AnyElement {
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
            let _ = trigger_peer_probe(ui, &peer_id);
        }
    });

    // Tier 1: Dual-perspective minimalist checkup body (Single-Peer or Global Overview)
    let primary_body = dynamic(move || {
        let running = netcheck_running.get();
        if let Some(peer_id) = ui.diag_focus_peer.get() {
            render_peer_checkup_body(ui, &peer_id, running, summary, p)
        } else {
            render_global_checkup_body(ui, running, summary, p)
        }
    });

    // Tier 2: Subtle collapsed technical drawer toggle (default collapsed)
    let toggle_details = dynamic(move || {
        let open = details_open.get();
        view()
            .flex_row()
            .justify_center()
            .pt(px(2.0))
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("技术参数")))
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(Color::TRANSPARENT)
                    .hover(|s| s.bg(p.bg_hover))
                    .on_press(move || details_open.set(!open))
                    .child(
                        text(if open { "收起技术参数" } else { "技术参数" })
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_3),
                    )
                    .child(
                        text(if open { "▴" } else { "▾" })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                    ),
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
                    .rounded(px(10.0))
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border);
                for line in lines {
                    box_view = box_view.child(
                        text(line)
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
                .child(diag_details_section(ui, summary, p))
        },
    );

    apple_sheet("连接体检与自诊断", 620.0, None, move || ui.close_overlay(), p)
        .child(primary_body)
        .child(toggle_details)
        .child(expanded_body)
        .into_element()
}

fn render_peer_checkup_body(
    ui: Ui,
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
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(8.0))
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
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

    let verdict_card = apple_group_card(p).child(
        view()
            .flex_row()
            .items_start()
            .gap(px(12.0))
            .p(px(14.0))
            .child(
                view()
                    .size(px(40.0))
                    .flex_shrink_0()
                    .rounded(px(12.0))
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
                        text(report.headline)
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(LineHeight::Multiple(1.35))
                            .text_color(p.text_1),
                    )
                    .child((!report.body.is_empty()).then(|| {
                        text(report.body)
                            .text_size(px(12.5))
                            .line_height(LineHeight::Multiple(1.5))
                            .text_color(p.text_2)
                    })),
            ),
    );

    let steps_card = render_diag_steps_card(report.steps, p);

    let (pri_label, pri_kind) = report.primary_action;
    let pri_running =
        running && matches!(pri_kind, DiagActionKind::RunNetcheck | DiagActionKind::PingPeer(_));
    let pri_btn_label = if pri_running { "探测中…" } else { pri_label };

    let mut actions_row = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0));
    if let Some((sec_label, sec_kind)) = report.secondary_action {
        actions_row = actions_row.child(action_button_sm(
            sec_label,
            ButtonVariant::Secondary,
            p,
            move || execute_diag_action(ui, summary, sec_kind.clone()),
        ));
    }
    actions_row = actions_row.child(
        action_button_sm(pri_btn_label, ButtonVariant::Primary, p, move || {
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
    running: bool,
    summary: Memo<Summary>,
    p: UiPalette,
) -> AnyElement {
    let report = evaluate_global_checkup(ui);
    let (icon, icon_bg, icon_fg) = diag_verdict_visual(report.tone, p);
    let (pri_label, pri_kind) = report.primary_action;
    let pri_running = running && matches!(pri_kind, DiagActionKind::RunNetcheck);
    let pri_btn_label = if pri_running { "体检中…" } else { pri_label };

    let verdict_card = apple_group_card(p).child(
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .p(px(14.0))
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        view()
                            .size(px(40.0))
                            .flex_shrink_0()
                            .rounded(px(12.0))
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
                                text(report.headline)
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .line_height(LineHeight::Multiple(1.35))
                                    .text_color(p.text_1),
                            )
                            .child((!report.subtitle.is_empty()).then(|| {
                                text(report.subtitle)
                                    .text_size(px(12.0))
                                    .line_height(LineHeight::Multiple(1.45))
                                    .text_color(p.text_2)
                            })),
                    ),
            )
            .child(
                action_button_sm(pri_btn_label, ButtonVariant::Primary, p, move || {
                    execute_diag_action(ui, summary, pri_kind.clone())
                })
                .disabled(pri_running),
            ),
    );

    let steps_card = render_diag_steps_card(report.steps, p);

    let peers_section = (!report.peer_rows.is_empty()).then(|| {
        let mut card = apple_group_card(p);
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
                    .on_press(move || ui.diag_focus_peer.set(Some(target_id.clone())))
                    .child(
                        apple_list_row(p, idx > 0)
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
                                    .child(badge(row.badge, row_tone, p))
                                    .child(
                                        text("›")
                                            .text_size(px(14.5))
                                            .text_color(p.text_3),
                                    ),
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
        let mut card = apple_group_card(p);
        for (idx, (service, fault)) in report.capability_faults.into_iter().enumerate() {
            let fault_key = fault.fault_key;
            let action_btn = (!fault.action_label.is_empty()).then(|| {
                action_button_xs(fault.action_label, ButtonVariant::Secondary, p, move || {
                    open_capability_service_overlay(ui, service)
                })
            });
            card = card.child(
                apple_list_row(p, idx > 0)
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
                                    .size(px(24.0))
                                    .rounded(px(6.0))
                                    .bg(Color::TRANSPARENT)
                                    .hover(|s| s.bg(p.bg_hover))
                                    .items_center()
                                    .justify_center()
                                    .on_press(move || ui.dismiss_capability_fault(fault_key.clone()))
                                    .child(icon_view(UiIcon::Close, 12.0, p.text_3)),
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

fn diag_details_section(ui: Ui, summary: Memo<Summary>, p: UiPalette) -> AnyElement {
    let mut ops_card = apple_group_card(p)
        // P2P Relay settings shortcut
        .child(
            button()
                .accessibility_label(Some(SharedString::from("P2P 中继服务器")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.overlay
                        .set(Some(Overlay::Settings(SettingsSheetPage::RelayFromDiag)));
                })
                .child(
                    apple_list_row(p, false)
                        .w_full()
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .gap(px(2.0))
                                .child(
                                    text("P2P 中继服务器")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("查看当前中继延迟状态与成员协助转发设置")
                                        .text_size(px(11.5))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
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
            apple_list_row(p, true)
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
                    let restart_btn =
                        action_button_xs("重启服务", ButtonVariant::Secondary, p, move || {
                            ui.send(Action::RestartBackgroundService);
                        });
                    if service_connected.get() {
                        button_row()
                            .child(restart_btn)
                            .child(action_button_xs(
                                "停止后台服务",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    ui.send(Action::ControlBackgroundService(false));
                                },
                            ))
                    } else {
                        button_row()
                            .child(action_button_xs(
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
    let log_row = apple_list_row(p, true)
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
                .child(action_button_xs(
                    "复制脱敏摘要",
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        set_clipboard(summary.with_untracked(Summary::to_clipboard_text));
                        ui.show_toast("已复制脱敏诊断摘要".to_owned());
                    },
                ))
                .child(when(
                    move || diagnostics::log_available(ui),
                    move || {
                        action_button_xs("导出脱敏日志", ButtonVariant::Primary, p, move || {
                            diagnostics::open_log(ui);
                        })
                    },
                )),
        );
    ops_card = ops_card.child(log_row);

    view()
        .flex_col()
        .gap(px(14.0))
        .child(diag_peer_links_section(ui, p))
        .child(crate::settings_v3::netcheck_panel(ui, ui.netcheck_expanded))
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_block_header("中继、服务与脱敏日志", p))
                .child(ops_card),
        )
        .into_element()
}

fn diag_peer_links_section(ui: Ui, p: UiPalette) -> AnyElement {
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
                    "全部设备",
                    active.is_none(),
                    move || selected_peer.set(None),
                    p,
                ));
                for (id, name) in &list {
                    let is_active = active.as_deref() == Some(id.as_str());
                    let id_clone = id.clone();
                    pills = pills.child(peer_filter_pill(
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
        let _ = ui;
        inline_note("当前平台宿主未开放实时链路探测与 4 模式测速。", Tone::Neutral, p).into_element()
    }
}

fn peer_filter_pill(
    label: &str,
    active: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label = label.to_owned();
    button()
        .px(px(10.0))
        .py(px(4.0))
        .rounded_full()
        .border_1()
        .border_color(if active { p.accent_border } else { p.border })
        .bg(if active { p.accent_soft } else { p.bg_card })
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

/// 480px single-layer Add Device Sheet with 3 subpages (`Root`, `Deliver`, `MoreInvites`).
pub(crate) fn render_add_device_sheet(
    ui: Ui,
    page: AddDeviceSheetPage,
    qr: QrCallbacks,
    p: UiPalette,
) -> AnyElement {
    let title = match page {
        AddDeviceSheetPage::Root => "添加设备",
        AddDeviceSheetPage::Deliver => "粘贴配对链接",
        AddDeviceSheetPage::MoreInvites => "入网码与临时访客",
    };

    let back: Option<(String, Rc<dyn Fn()>)> = match page {
        AddDeviceSheetPage::Root => None,
        _ => Some((
            "添加设备".to_owned(),
            Rc::new(move || ui.overlay.set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)))),
        )),
    };

    let body = match page {
        AddDeviceSheetPage::Root => add_device_root(ui, qr, p),
        AddDeviceSheetPage::Deliver => add_device_deliver(ui, qr, p),
        AddDeviceSheetPage::MoreInvites => add_device_more_invites(ui, p),
    };

    apple_sheet(title, 480.0, back, move || ui.close_overlay(), p)
        .child(body)
        .into_element()
}

fn can_approve(snapshot: &Snapshot) -> bool {
    snapshot.administrator
        && !matches!(
            snapshot.service_access_tier,
            Some(LocalApiAccessTier::ReadOnly)
        )
}

fn add_device_root(ui: Ui, qr: QrCallbacks, p: UiPalette) -> AnyElement {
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
    let active_precode: Signal<Option<Rc<RefCell<Option<LocalApiSecret>>>>> =
        signal_with(None, SignalEquals::Never);
    let copied_precode = signal(None::<Result<(), &'static str>>);

    effect(move || {
        if !precode_open.get() {
            return;
        }
        let secret = state.with(|s| {
            s.one_shot_secret
                .as_ref()
                .filter(|r| r.kind == OneShotSecretKind::Precode)
                .cloned()
        });
        if let Some(receipt) = secret
            && let Some(value) = receipt.take()
        {
            active_precode.set(Some(Rc::new(RefCell::new(Some(value)))));
            copied_precode.set(None);
        }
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
                    text(move || format!("待你批准（{}）", requests.with(Vec::len)))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(
                    apple_group_card(p)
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
                                apple_list_row(p, index.get_untracked() > 0)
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
                                                text(format!("节点 {short}"))
                                                    .font_family("Consolas, monospace")
                                                    .text_size(px(11.0))
                                                    .text_color(p.text_3),
                                            ),
                                    )
                                    .child(
                                        button_row()
                                            .child(action_button_xs(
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
                                            .child(action_button_xs(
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
    let qr_card = apple_group_card(p)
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
                        .child(action_button_sm(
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
                                    .p(px(10.0))
                                    .rounded(px(12.0))
                                    // Keep white quiet-zone for QR scannability in dark mode.
                                    .bg(Color::rgba(255, 255, 255, 255))
                                    .border_1()
                                    .border_color(p.border)
                                    .child(
                                        image(src)
                                            .w(px(188.0))
                                            .aspect_ratio(1.0)
                                            .label("设备邀请二维码"),
                                    )
                            }))
                            .child(dynamic(move || {
                                let shareable = shareable.clone();
                                action_button_sm(
                                    if copied_invite.get() == Some(Ok(())) {
                                        "已复制邀请链接"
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
                            .px(px(14.0))
                            .py(px(10.0))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .bg(Color::TRANSPARENT)
                            .hover(|s| s.bg(p.bg_hover))
                            .on_press(move || {
                                let next = !precode_open.get_untracked();
                                precode_open.set(next);
                                if next {
                                    active_precode.set(None);
                                    copied_precode.set(None);
                                    ui.send(Action::CreatePrecode {
                                        note: None,
                                        ttl_secs: 900,
                                        max_uses: 1,
                                    });
                                } else {
                                    active_precode.set(None);
                                    copied_precode.set(None);
                                    ui.send(Action::ClearOneShotSecret);
                                }
                            })
                            .child(
                                text("无值守设备：改用一次性免审批入网码")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.accent),
                            )
                            .child(
                                text(move || if precode_open.get() { "▴" } else { "▾" })
                                    .text_size(px(12.5))
                                    .text_color(p.text_3),
                            ),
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
                                    text("有效期 15 分钟 · 单次使用，新设备凭此码可直接加入，无需二次点击批准。")
                                        .text_size(px(11.5))
                                        .text_color(p.text_2),
                                )
                                .child(dynamic(move || match active_precode.get() {
                                    None => text("正在生成一次性免审批入网码…")
                                        .text_size(px(12.0))
                                        .text_color(p.text_3)
                                        .into_element(),
                                    Some(holder) => {
                                        let copy_holder = holder.clone();
                                        button_row()
                                            .child(dynamic(move || {
                                                let copy_holder = copy_holder.clone();
                                                action_button_xs(
                                                    if copied_precode.get() == Some(Ok(())) {
                                                        "已复制 · 再次复制"
                                                    } else {
                                                        "复制一次性入网码"
                                                    },
                                                    ButtonVariant::Primary,
                                                    p,
                                                    move || {
                                                        if let Some(secret) =
                                                            copy_holder.borrow().as_ref()
                                                        {
                                                            let res = copy_local_only_secret(
                                                                secret.as_str(),
                                                            );
                                                            if res.is_ok() {
                                                                ui.show_toast("已复制一次性入网码".to_owned());
                                                            }
                                                            copied_precode.set(Some(res));
                                                        }
                                                    },
                                                )
                                            }))
                                            .child(action_button_xs(
                                                "换一个",
                                                ButtonVariant::Secondary,
                                                p,
                                                move || {
                                                    active_precode.set(None);
                                                    copied_precode.set(None);
                                                    ui.send(Action::ClearOneShotSecret);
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
                                    copied_precode
                                        .get()
                                        .and_then(Result::err)
                                        .map(|err| inline_note(err, Tone::Red, p))
                                }))
                        },
                    ))
            },
        ));

    // Section 3: Two subpage navigation rows (Deliver & MoreInvites)
    let subpage_card = apple_group_card(p)
        .child(
            button()
                .accessibility_label(Some(SharedString::from("扫描或粘贴新设备的配对链接")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.overlay
                        .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Deliver)));
                })
                .child(
                    apple_list_row(p, false)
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
                        .child(text("›").text_size(px(16.0)).text_color(p.text_3)),
                ),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from("入网码与临时访客管理")))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.overlay
                        .set(Some(Overlay::AddDevice(AddDeviceSheetPage::MoreInvites)));
                })
                .child(
                    apple_list_row(p, true)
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
                                    text(move || {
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
                                .child(text("›").text_size(px(16.0)).text_color(p.text_3)),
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

fn add_device_deliver(ui: Ui, qr: QrCallbacks, p: UiPalette) -> AnyElement {
    let draft = signal(String::new());
    let error = signal(String::new());
    let delivered = signal(false);

    effect(move || {
        draft.with(|_| ());
        error.set(String::new());
    });

    let host_error = computed(move || {
        ui.state.with(|s| {
            s.last_error
                .as_ref()
                .or(s.service_last_error.as_ref())
                .map(|e| crate::sanitize_diagnostic_text(&e.text))
        })
    });

    dynamic(move || {
        if delivered.get() {
            return apple_group_card(p)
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
                        .child(dynamic(move || {
                            host_error
                                .get()
                                .filter(|m| !m.is_empty())
                                .map(|msg| inline_note(msg, Tone::Red, p))
                        }))
                        .child(
                            button_row()
                                .child(action_button_sm(
                                    "继续粘贴其他设备",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        draft.set(String::new());
                                        delivered.set(false);
                                    },
                                ))
                                .child(action_button_sm(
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

        apple_group_card(p)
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
                            .child(action_button_sm(
                                "从剪贴板粘贴",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    spawn(async move {
                                        let value = clipboard_string().await;
                                        let link = received_link(&value);
                                        let _ = draft.try_set(link);
                                    });
                                },
                            )),
                    )
                    .child(
                        input()
                            .w_full()
                            .h(px(36.0))
                            .px(px(10.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(p.border_strong)
                            .bg(p.bg_card)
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
                        let ready = !draft.with(|v| v.trim().is_empty());
                        action_button(
                            "发送邀请",
                            ButtonVariant::Primary,
                            ready,
                            move || {
                                let code = received_link(&draft.get_untracked());
                                if code.is_empty() {
                                    return;
                                }
                                ui.send(Action::Deliver(code));
                                delivered.set(true);
                            },
                            p,
                        )
                        .w_full()
                    })),
            )
            .into_element()
    })
}

fn add_device_more_invites(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let now = signal(now_ms());
    set_interval(Duration::from_secs(30), move || now.set(now_ms()));

    // Inline one-shot receipt banner (zero nested modal!)
    let receipt_banner = one_shot_inline_banner(ui, p);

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
                    text(move || format!("免审批入网码（{}）", precodes.with(Vec::len)))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_3),
                )
                .child(when(can_create_precode, move || {
                    dynamic(move || {
                        action_button_xs(
                            if precode_form_open.get() {
                                "收起"
                            } else {
                                "+ 新建入网码"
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
                apple_group_card(p).child(
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(14.0))
                        .child(
                            input()
                                .w_full()
                                .h(px(34.0))
                                .px(px(10.0))
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(p.border_strong)
                                .bg(p.bg_card)
                                .text_color(p.text_1)
                                .label("入网码备注")
                                .placeholder("备注（可选，例如：办公室台式机）")
                                .value(move || precode_note.get())
                                .on_change(move |v: &str| precode_note.set(v.to_owned())),
                        )
                        .child(dynamic(move || {
                            apple_seg_bar(p)
                                .child(apple_seg_item(
                                    "15 分钟",
                                    precode_ttl.get() == 900,
                                    move || precode_ttl.set(900),
                                    p,
                                ))
                                .child(apple_seg_item(
                                    "1 小时",
                                    precode_ttl.get() == 3_600,
                                    move || precode_ttl.set(3_600),
                                    p,
                                ))
                                .child(apple_seg_item(
                                    "24 小时",
                                    precode_ttl.get() == 86_400,
                                    move || precode_ttl.set(86_400),
                                    p,
                                ))
                        }))
                        .child(dynamic(move || {
                            apple_seg_bar(p)
                                .child(apple_seg_item(
                                    "单次使用",
                                    precode_uses.get() == 1,
                                    move || precode_uses.set(1),
                                    p,
                                ))
                                .child(apple_seg_item(
                                    "限用 5 次",
                                    precode_uses.get() == 5,
                                    move || precode_uses.set(5),
                                    p,
                                ))
                        }))
                        .child(
                            button_row()
                                .child(action_button_sm(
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
                                .child(action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                                    precode_form_open.set(false);
                                })),
                        ),
                )
            },
        ))
        .child(
            when(
                move || precodes.with(Vec::is_empty),
                move || {
                    apple_group_card(p).child(
                        view().p(px(14.0)).child(
                            text("暂无免审批入网码。")
                                .text_size(px(12.5))
                                .text_color(p.text_3),
                        ),
                    )
                },
            )
            .otherwise(move || {
                apple_group_card(p).child(each(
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
                            apple_list_row(p, index.get_untracked() > 0)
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
                                            text(format!(
                                                "{uses} · {}",
                                                remaining_label(c.expires_at_unix_ms, latest)
                                            ))
                                            .text_size(px(11.5))
                                            .text_color(p.text_2),
                                        ),
                                )
                                .child(can_revoke.then(|| {
                                    action_button_xs("撤销", ButtonVariant::Danger, p, move || {
                                        ui.send(Action::RevokePrecode { id });
                                    })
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
            text(move || format!("临时访客凭证（{}）", guests.with(Vec::len)))
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_3),
        )
        // Inline top form (no nested modal, only real supported `guest_services()`)
        .child(apple_group_card(p).child(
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
                            "前往开启本机服务 ›"
                        } else {
                            "返回首页开启接收文件或剪贴板 ›"
                        };
                        return view()
                            .flex_col()
                            .gap(px(6.0))
                            .child(inline_note(empty_hint, Tone::Neutral, p))
                            .child(
                                action_button_xs(
                                    action_label,
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        if dev_on {
                                            ui.overlay.set(Some(Overlay::Settings(
                                                SettingsSheetPage::LocalServices,
                                            )));
                                        } else {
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
                    let mut bar = apple_seg_bar(p);
                    for svc in choices {
                        bar = bar.child(apple_seg_item(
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
                        .h(px(34.0))
                        .px(px(10.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(p.border_strong)
                        .bg(p.bg_card)
                        .text_color(p.text_1)
                        .label("访客备注")
                        .placeholder("备注（可选，例如：临时传文件）")
                        .value(move || guest_alias.get())
                        .on_change(move |v: &str| guest_alias.set(v.to_owned())),
                )
                .child(dynamic(move || {
                    apple_seg_bar(p)
                        .child(apple_seg_item(
                            "1 小时",
                            guest_ttl.get() == 3_600,
                            move || guest_ttl.set(3_600),
                            p,
                        ))
                        .child(apple_seg_item(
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
                    action_button(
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
        ))
        .child(when(
            move || !guests.with(Vec::is_empty),
            move || {
                apple_group_card(p).child(each(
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
                            apple_list_row(p, index.get_untracked() > 0)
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
                                            text(format!(
                                                "{} · {}",
                                                guest_service_label(g.service),
                                                remaining_label(expires, latest)
                                            ))
                                            .text_size(px(11.5))
                                            .text_color(p.text_2),
                                        ),
                                )
                                .child((!expired && !g.ended).then(|| {
                                    action_button_xs("撤销", ButtonVariant::Danger, p, move || {
                                        if now_ms() < expires {
                                            ui.send(Action::RevokeGuest { id });
                                        }
                                    })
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

fn one_shot_inline_banner(ui: Ui, p: UiPalette) -> AnyElement {
    let receipt = computed(move || ui.state.with(|s| s.one_shot_secret.clone()));
    dynamic(move || {
        let receipt = receipt.get()?;
        let secret = Rc::new(RefCell::new(Some(receipt.take()?)));
        let open = signal(true);
        let copied = signal(None::<Result<(), &'static str>>);
        let (title, copy_label) = match receipt.kind {
            OneShotSecretKind::Precode => ("新入网码已生成", "复制入网码"),
            OneShotSecretKind::Guest => ("临时访客链接已生成", "复制访客链接"),
        };
        Some(when(
            move || open.get(),
            move || {
                let copy_ref = secret.clone();
                let dismiss_ref = secret.clone();
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(14.0))
                    .rounded(px(14.0))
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
                                let copy_ref = copy_ref.clone();
                                action_button_xs(
                                    if copied.get() == Some(Ok(())) {
                                        "已复制 · 再次复制"
                                    } else {
                                        copy_label
                                    },
                                    ButtonVariant::Primary,
                                    p,
                                    move || {
                                        if let Some(s) = copy_ref.borrow().as_ref() {
                                            let res = copy_local_only_secret(s.as_str());
                                            if res.is_ok() {
                                                ui.show_toast("已复制到剪贴板".to_owned());
                                            }
                                            copied.set(Some(res));
                                        }
                                    },
                                )
                            }))
                            .child(action_button_xs("收起", ButtonVariant::Ghost, p, move || {
                                drop(dismiss_ref.borrow_mut().take());
                                open.set(false);
                                ui.send(Action::ClearOneShotSecret);
                            })),
                    )
                    .child(dynamic(move || {
                        copied
                            .get()
                            .and_then(Result::err)
                            .map(|err| inline_note(err, Tone::Red, p))
                    }))
            },
        ))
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
pub(crate) fn live_pill_active(ui: Ui) -> bool {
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
                        color: Color::rgba(15, 23, 42, 80),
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
                                            text(format!(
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
                                            text(label)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.toast_text),
                                        ),
                                )
                                .child(dark_pill_btn(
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
        .bg(p.bg_canvas)
        .border_1()
        .border_color(p.border_strong)
        .overflow_hidden()
        .shadow([BoxShadow {
            offset_y: px(16.0),
            blur: px(44.0),
            color: Color::rgba(15, 23, 42, 64),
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
                .bg(p.bg_card)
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
    label: &'static str,
    bg: Color,
    fg: Color,
    on_press: impl Fn() + 'static,
) -> AnyElement {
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

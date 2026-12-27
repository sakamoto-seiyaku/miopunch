//! Windows 11 Fluent 2 full-page Settings (`Route::SettingsPage(page)`):
//! 28px BreadcrumbBar header + unified 980px SettingsCard stack +
//! shared Fluent ToggleSwitch, WinUI 3 ContentDialog modals, and complete
//! NetworkAccessPolicy (`接入策略`) editor across all 5 real subpages.

use std::{collections::BTreeSet, rc::Rc};

use miocube_types::{NodeId, VerifyingKeyId, host_ipc::LocalApiSecret};
use nsh_base::{button, dialog, input};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, each, when},
    prelude::*,
};

use crate::{
    Route, SettingsSheetPage, Ui,
    devices_v3::{device_name, host_ready},
    node::{
        AclService, AclServiceSummary, Action, CustomNodeCapability, CustomNodeProbeResult,
        CustomNodeProbeUiState, CustomNodeSpec, DataRelayRule, LocalNetworkPrefs,
        NetworkAccessPolicy, NetworkPolicyValidationError, OFFICIAL_CLOUDFLARE_STUN_URL,
        OFFICIAL_HTTPS_OBSERVER_URL, OFFICIAL_IRC_SIGNALING_URL, OFFICIAL_IROH_RELAY_URL,
        OFFICIAL_MQTT_SIGNALING_URL, ObservationRule, ObservationTransportKind,
        RelayAuthProbeOutcome, SignalingRule, SignalingTransportKind, split_url_and_token,
    },
    recovery_v3::{button_row, recovery_save_view},
    settings_sheet_v4::{
        DEV_SERVICE_ORDER, PeerChoice, advanced_summary_memo, appearance_summary,
        backup_status_note, dispatch_leave_local_network, display_name_memo,
        encrypted_backup_form, is_daily_service, local_service_meta, member_relay_status_memo,
        member_relay_supported, mount_vn_acl_autoload_effect, netcheck_relay_status_view,
        page_title, peers_memo, relay_summary_memo, secret_job_running, segmented_verify_form,
        serve_port_count_memo, serve_ports_manage_subrow, service_acl_body, services_memo,
        set_member_relay_enabled, style_input, switch_theme_accent, switch_theme_appearance,
        theme_accent_swatch, toggle_dynamic_accent, verification_result_view, vip_preset_buttons,
        vn_rules_description, vn_status_description, vn_summary_memo,
    },
    shell_win11_v4::fluent_toggle_switch,
    terminal_launch::TERMINAL_APP_OPTIONS,
    theme_v4::{AccentPreset, AppearanceMode},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs, badge,
        grouped_node_id, inline_note,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayLeaveTarget {
    SettingsRoot,
    SettingsAdvanced,
    Diagnostics,
}

/// Render the Windows 11 Fluent 2 full-page Settings route.
pub(crate) fn render_page(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> AnyElement {
    let relay_dirty = signal(false);
    let pending_leave = signal(None::<RelayLeaveTarget>);

    let body = match page {
        SettingsSheetPage::Root => root_page(ui, p),
        SettingsSheetPage::Advanced => advanced_page(ui, p),
        SettingsSheetPage::Backup => backup_page(ui, p),
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => {
            relay_page(ui, p, relay_dirty)
        }
        SettingsSheetPage::LocalServices => local_services_page(ui, p),
    };

    let leave_dialog = when(
        move || pending_leave.get().is_some(),
        move || {
            let body = view().child(
                text("当前「接入策略」草稿尚未保存并生效，离开将放弃本次修改。")
                    .text_size(px(13.0))
                    .text_color(p.text_2),
            );
            let footer = view()
                .flex_row()
                .w_full()
                .justify_end()
                .gap(px(8.0))
                .child(action_button_sm("留在本页", ButtonVariant::Secondary, p, move || {
                    pending_leave.set(None);
                }))
                .child(action_button_sm("放弃修改并离开", ButtonVariant::Danger, p, move || {
                    let target = pending_leave.get_untracked();
                    pending_leave.set(None);
                    relay_dirty.set(false);
                    match target {
                        Some(RelayLeaveTarget::SettingsRoot) => {
                            ui.navigate(Route::SettingsPage(SettingsSheetPage::Root));
                        }
                        Some(RelayLeaveTarget::SettingsAdvanced) => {
                            ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced));
                        }
                        Some(RelayLeaveTarget::Diagnostics) => {
                            ui.navigate(Route::SettingsPage(SettingsSheetPage::Root));
                            ui.open_diag(None);
                        }
                        None => {}
                    }
                }));
            fluent_content_dialog(
                "放弃未保存的修改？",
                move || pending_leave.set(None),
                body,
                footer,
                p,
            )
        },
    );

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .bg(Color::TRANSPARENT)
        .child(
            view()
                .w_full()
                .items_center()
                .child(
                    view()
                        .w_full()
                        .max_w(px(980.0))
                        .px(px(36.0))
                        .pt(px(24.0))
                        .pb(px(32.0))
                        .flex_col()
                        .gap(px(16.0))
                        .child(fluent_breadcrumb_bar(
                            ui,
                            page,
                            relay_dirty,
                            pending_leave,
                            p,
                        ))
                        .child(body),
                ),
        )
        .child(leave_dialog)
        .into_element()
}

// ---------------------------------------------------------------------------
// Fluent 2 native primitives
// ---------------------------------------------------------------------------

fn fluent_breadcrumb_bar(
    ui: Ui,
    page: SettingsSheetPage,
    relay_dirty: Signal<bool>,
    pending_leave: Signal<Option<RelayLeaveTarget>>,
    p: UiPalette,
) -> View {
    let crumb_link = |label: &'static str, on_press: Rc<dyn Fn()>| {
        button()
            .accessibility_label(Some(SharedString::from(format!("返回 {label}"))))
            .px(px(6.0))
            .py(px(2.0))
            .rounded(px(4.0))
            .bg(Color::TRANSPARENT)
            .hover(move |s| s.bg(p.bg_hover))
            .on_press(move || on_press())
            .child(
                text(label)
                    .text_size(px(28.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_2),
            )
    };

    let sep = || {
        text("›")
            .text_size(px(22.0))
            .font_weight(FontWeight::NORMAL)
            .text_color(p.text_3)
    };

    let current = |label: &'static str| {
        text(label)
            .text_size(px(28.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text_1)
    };

    let mut bar = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .pb(px(4.0));

    match page {
        SettingsSheetPage::Root => {
            bar = bar.child(current("设置"));
        }
        SettingsSheetPage::Backup | SettingsSheetPage::Advanced => {
            bar = bar
                .child(crumb_link(
                    "设置",
                    Rc::new(move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Root))),
                ))
                .child(sep())
                .child(current(page_title(page)));
        }
        SettingsSheetPage::LocalServices => {
            bar = bar
                .child(crumb_link(
                    "设置",
                    Rc::new(move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Root))),
                ))
                .child(sep())
                .child(crumb_link(
                    "进阶能力与调试",
                    Rc::new(move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced))),
                ))
                .child(sep())
                .child(current(page_title(page)));
        }
        SettingsSheetPage::Relay => {
            bar = bar
                .child(crumb_link(
                    "设置",
                    Rc::new(move || {
                        if relay_dirty.get_untracked() {
                            pending_leave.set(Some(RelayLeaveTarget::SettingsRoot));
                        } else {
                            ui.navigate(Route::SettingsPage(SettingsSheetPage::Root));
                        }
                    }),
                ))
                .child(sep())
                .child(crumb_link(
                    "进阶能力与调试",
                    Rc::new(move || {
                        if relay_dirty.get_untracked() {
                            pending_leave.set(Some(RelayLeaveTarget::SettingsAdvanced));
                        } else {
                            ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced));
                        }
                    }),
                ))
                .child(sep())
                .child(current("接入策略"));
        }
        SettingsSheetPage::RelayFromDiag => {
            bar = bar
                .child(crumb_link(
                    "连接体检",
                    Rc::new(move || {
                        if relay_dirty.get_untracked() {
                            pending_leave.set(Some(RelayLeaveTarget::Diagnostics));
                        } else {
                            ui.navigate(Route::SettingsPage(SettingsSheetPage::Root));
                            ui.open_diag(None);
                        }
                    }),
                ))
                .child(sep())
                .child(current("接入策略"));
        }
    }
    bar
}

fn fluent_section_heading(title: &'static str, p: UiPalette) -> Text {
    text(title)
        .text_size(px(14.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_1)
}

fn fluent_section_header(
    title: &'static str,
    desc: &'static str,
    right: Option<AnyElement>,
    p: UiPalette,
) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .pt(px(6.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_baseline()
                .gap(px(10.0))
                .child(fluent_section_heading(title, p))
                .child(text(desc).text_size(px(12.0)).text_color(p.text_2)),
        )
        .child(right)
}

fn fluent_card_stack() -> View {
    view().flex_col().w_full().gap(px(4.0))
}

fn fluent_card(p: UiPalette) -> View {
    view()
        .flex_col()
        .w_full()
        .rounded(px(4.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
}

fn fluent_card_header_row() -> View {
    view()
        .flex_row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .px(px(16.0))
        .py(px(12.0))
}

fn fluent_card_title(label: &'static str, p: UiPalette) -> Text {
    text(label)
        .text_size(px(14.0))
        .font_weight(FontWeight::NORMAL)
        .text_color(p.text_1)
}

fn fluent_icon_slot(icon: UiIcon, p: UiPalette) -> View {
    view()
        .size(px(20.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .child(icon_view(icon, 17.0, p.text_2))
}

fn fluent_nav_card(
    icon: UiIcon,
    title: &'static str,
    subtitle: &'static str,
    trailing: impl Fn() -> String + 'static,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .rounded(px(4.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .hover(move |s| s.bg(p.bg_hover).border_color(p.card_hover_border))
        .on_press(on_press)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(icon, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title(title, p))
                                .child(
                                    text(subtitle)
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(8.0))
                        .child(text(trailing).text_size(px(12.5)).text_color(p.text_2))
                        .child(text("›").text_size(px(16.0)).text_color(p.text_3)),
                ),
        )
        .into_element()
}

/// Authentic WinUI 3 `ContentDialog`: left-aligned 20px SemiBold title, no top-right X,
/// dedicated recessed footer bar.
fn fluent_content_dialog(
    title: impl Into<String>,
    on_cancel: impl Fn() + 'static,
    body: View,
    footer: View,
    p: UiPalette,
) -> AnyElement {
    let title = title.into();
    let on_cancel = Rc::new(on_cancel);
    let cancel_esc = on_cancel.clone();
    let cancel_scrim = on_cancel;
    let scrim_color = crate::theme_v4::fluent_dialog_scrim_bg(p);
    let dialog_shadow = crate::theme_v4::fluent_dialog_shadow(p);

    dialog()
        .label(title.clone())
        .animation(ModalAnimation::None)
        .on_cancel(move || cancel_esc())
        .child(
            view()
                .size_full()
                .items_center()
                .justify_center()
                .p(px(20.0))
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .bg(scrim_color)
                        .focusable(false)
                        .accessible(false)
                        .on_press(move || cancel_scrim()),
                )
                .child(
                    view()
                        .w(px(480.0))
                        .max_w(relative(0.94))
                        .max_h(relative(0.88))
                        .flex_col()
                        .rounded(px(8.0))
                        .bg(if p.is_dark() {
                            Color::rgba(44, 44, 44, 255)
                        } else {
                            Color::rgba(255, 255, 255, 255)
                        })
                        .border_1()
                        .border_color(p.border_strong)
                        .overflow_hidden()
                        .shadow([BoxShadow {
                            offset_y: px(28.0),
                            blur: px(64.0),
                            color: dialog_shadow,
                            ..BoxShadow::default()
                        }])
                        .child(
                            scroll().min_h(px(0.0)).flex_shrink(1.0).child(
                                view()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .px(px(24.0))
                                    .pt(px(22.0))
                                    .pb(px(18.0))
                                    .child(
                                        text(title)
                                            .text_size(px(20.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_1),
                                    )
                                    .child(body),
                            ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .flex_shrink_0()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .px(px(24.0))
                                .py(px(14.0))
                                .bg(p.bg_subtle)
                                .border_t_1()
                                .border_t_color(p.border)
                                .child(footer),
                        ),
                ),
        )
        .into_element()
}

fn fluent_expander_body(p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(10.0))
        .px(px(16.0))
        .py(px(14.0))
        .bg(p.bg_subtle)
        .border_t_1()
        .border_t_color(p.border)
}

// ---------------------------------------------------------------------------
// Subpage 1: Root
// ---------------------------------------------------------------------------

fn root_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let editing_name = signal(false);
    let name_draft = signal(String::new());
    let display_name = display_name_memo(state);
    let has_alias = computed(move || state.with(|s| s.has_device_alias));
    let advanced_summary = advanced_summary_memo(ui);

    // 1. Device identity card (SettingsExpander)
    let card_name = fluent_card(p)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Desktop, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("本机名称", p))
                                .child(
                                    text(move || {
                                        let name = display_name.get();
                                        if has_alias.get() {
                                            format!("{name}（自定义）")
                                        } else {
                                            format!("{name}（系统默认）")
                                        }
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    if editing_name.get() {
                        action_button_sm("收起", ButtonVariant::Ghost, p, move || {
                            editing_name.set(false);
                        })
                        .into_element()
                    } else {
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(has_alias.get().then(|| {
                                action_button_sm("恢复默认", ButtonVariant::Ghost, p, move || {
                                    ui.send(Action::UseSystemName);
                                })
                            }))
                            .child(action_button_sm("编辑", ButtonVariant::Secondary, p, move || {
                                name_draft.set(display_name.get_untracked());
                                editing_name.set(true);
                            }))
                            .into_element()
                    }
                })),
        )
        .child(when(
            move || editing_name.get(),
            move || {
                fluent_expander_body(p)
                    .child(
                        style_input(input(), p)
                            .label("本机名称")
                            .placeholder("输入新名称")
                            .value(move || name_draft.get())
                            .on_change(move |value: &str| name_draft.set(value.to_owned())),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .child(dynamic(move || {
                                let valid = !name_draft.with(|v| v.trim().is_empty());
                                action_button(
                                    "保存名称",
                                    ButtonVariant::Primary,
                                    valid,
                                    move || {
                                        let trimmed = name_draft.get_untracked().trim().to_owned();
                                        if !trimmed.is_empty() {
                                            ui.send(Action::SaveAlias(trimmed));
                                            editing_name.set(false);
                                        }
                                    },
                                    p,
                                )
                            }))
                            .child(when(
                                move || has_alias.get(),
                                move || {
                                    action_button_sm(
                                        "恢复默认",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            ui.send(Action::UseSystemName);
                                            editing_name.set(false);
                                        },
                                    )
                                },
                            ))
                            .child(action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                                editing_name.set(false);
                            })),
                    )
            },
        ));

    // 2. Appearance section (Fluent 2 Personalization)
    let appearance_group = fluent_appearance_section(ui, p);

    // 3. Runtime & connectivity section
    let card_autostart = fluent_autostart_card(ui, p);
    let card_tray = fluent_tray_card(ui, p);
    let card_sync = fluent_sync_card(ui, p);
    let card_diag = fluent_nav_card(
        UiIcon::Activity,
        "连接体检",
        "检查 P2P 直连、NAT 穿透状态与后台服务健康度",
        || "立即检测".to_owned(),
        move || ui.open_diag(None),
        p,
    );

    // 4. Security & Advanced section
    let card_backup = fluent_nav_card(
        UiIcon::Shield,
        "安全、备份与退出网络",
        "加密备份包导出、离线恢复卡校验与退出当前私有网",
        || "备份与恢复".to_owned(),
        move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Backup)),
        p,
    );
    let card_advanced = fluent_nav_card(
        UiIcon::Settings,
        "进阶能力与调试",
        "开启远程开发、虚拟私网、实时诊断条与接入策略选项",
        move || advanced_summary.get(),
        move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced)),
        p,
    );

    let card_quit = fluent_desktop_quit_card(ui, p);

    let mut runtime_stack = fluent_card_stack().child(card_autostart);
    if let Some(tray) = card_tray {
        runtime_stack = runtime_stack.child(tray);
    }
    runtime_stack = runtime_stack.child(card_sync).child(card_diag);

    view()
        .flex_col()
        .w_full()
        .gap(px(18.0))
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("设备", p))
                .child(fluent_card_stack().child(card_name)),
        )
        .child(appearance_group)
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("运行与常驻", p))
                .child(runtime_stack),
        )
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("安全与进阶", p))
                .child(fluent_card_stack().child(card_backup).child(card_advanced)),
        )
        .child(card_quit)
        .into_element()
}

fn fluent_appearance_section(ui: Ui, p: UiPalette) -> View {
    let mode_card = fluent_card(p).child(
        fluent_card_header_row()
            .flex_wrap()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(200.0))
                    .items_center()
                    .gap(px(14.0))
                    .child(fluent_icon_slot(UiIcon::Monitor, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(fluent_card_title("选择你的模式", p))
                            .child(
                                text(move || appearance_summary(ui.theme_config.get()))
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            )
            .child(dynamic(move || {
                let active_mode = ui.theme_config.get().appearance;
                AppearanceMode::ALL.into_iter().fold(
                    view()
                        .flex_row()
                        .items_center()
                        .h(px(32.0))
                        .gap(px(2.0))
                        .p(px(2.0))
                        .rounded(px(4.0))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border),
                    |bar, mode| {
                        let active = active_mode == mode;
                        bar.child(
                            button()
                                .accessibility_label(Some(SharedString::from(mode.label())))
                                .px(px(12.0))
                                .h(px(26.0))
                                .rounded(px(3.0))
                                .items_center()
                                .justify_center()
                                .border_1()
                                .bg(if active {
                                    p.bg_card
                                } else {
                                    Color::TRANSPARENT
                                })
                                .border_color(if active {
                                    p.border
                                } else {
                                    Color::TRANSPARENT
                                })
                                .when(!active, |b| b.hover(move |s| s.bg(p.bg_hover)))
                                .on_press(move || switch_theme_appearance(ui, mode))
                                .child(
                                    text(mode.label())
                                        .text_size(px(12.0))
                                        .font_weight(if active {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if active { p.text_1 } else { p.text_2 }),
                                ),
                        )
                    },
                )
            })),
    );

    let system_accent_card = fluent_card(p).child(
        fluent_card_header_row()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(14.0))
                    .child(fluent_icon_slot(UiIcon::Settings, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(fluent_card_title("跟随 Windows 系统主题色", p))
                            .child(
                                text("自动同步系统个性化强调色；关闭或点选下方预设可自定义。")
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            )
            .child(fluent_toggle_switch(
                Some(SharedString::from("跟随 Windows 系统主题色")),
                move || ui.theme_config.get().use_dynamic_system_accent,
                false,
                true,
                move |next| toggle_dynamic_accent(ui, next),
                p,
            )),
    );

    let swatch_matrix_card = fluent_card(p)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .gap(px(2.0))
                        .child(fluent_card_title("强调色预设", p))
                        .child(
                            text(move || {
                                let cfg = ui.theme_config.get();
                                if cfg.use_dynamic_system_accent {
                                    "当前已跟随系统主题色，点击任意色块将切换为自定义预设。"
                                        .to_owned()
                                } else {
                                    format!("当前强调色：{}", cfg.accent.label())
                                }
                            })
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || {
                    let cfg = ui.theme_config.get();
                    AccentPreset::ALL.into_iter().fold(
                        view().flex_row().flex_wrap().items_center().gap(px(8.0)),
                        |row, preset| {
                            let selected =
                                !cfg.use_dynamic_system_accent && cfg.accent == preset;
                            let swatch = theme_accent_swatch(preset);
                            row.child(
                                button()
                                    .accessibility_label(Some(SharedString::from(preset.label())))
                                    .size(px(24.0))
                                    .rounded(px(4.0))
                                    .bg(swatch)
                                    .items_center()
                                    .justify_center()
                                    .when(selected, |b| b.border_2().border_color(p.text_1))
                                    .when(!selected, |b| {
                                        b.border_1()
                                            .border_color(p.border)
                                            .hover(move |s| s.border_color(p.text_2))
                                    })
                                    .on_press(move || switch_theme_accent(ui, preset))
                                    .child(selected.then(|| {
                                        text("✓")
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.on_accent)
                                    })),
                            )
                        },
                    )
                })),
        );

    view()
        .flex_col()
        .gap(px(8.0))
        .child(fluent_section_heading("外观", p))
        .child(
            fluent_card_stack()
                .child(mode_card)
                .child(system_accent_card)
                .child(swatch_matrix_card),
        )
}

fn fluent_autostart_card(ui: Ui, p: UiPalette) -> View {
    #[cfg(target_os = "android")]
    {
        let boot_enabled = computed(move || {
            ui.state
                .with(|s| matches!(s.auto_start_on_boot, Some(Ok(true))))
        });
        let boot_ready =
            computed(move || ui.state.with(|s| matches!(s.auto_start_on_boot, Some(Ok(_)))));
        fluent_card(p).child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Devices, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("开机自动启动", p))
                                .child(
                                    text("设备重启后自动启动 MioCube 后台服务。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    fluent_toggle_switch(
                        Some(SharedString::from("开机自动启动")),
                        move || boot_enabled.get(),
                        !boot_ready.get(),
                        true,
                        move |next| ui.send(Action::SetAutoStartOnBoot(next)),
                        p,
                    )
                })),
        )
    }

    #[cfg(not(target_os = "android"))]
    {
        let autostart_enabled = computed(move || ui.state.with(|s| s.effective_desktop_autostart()));
        fluent_card(p).child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Desktop, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("开机自动启动", p))
                                .child(
                                    text("系统登录后自动启动 MioCube 并保持后台连接。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(fluent_toggle_switch(
                    Some(SharedString::from("开机自动启动")),
                    move || autostart_enabled.get(),
                    false,
                    true,
                    move |next| ui.send(Action::SetDesktopAutostart(next)),
                    p,
                )),
        )
    }
}

fn fluent_tray_card(ui: Ui, p: UiPalette) -> Option<View> {
    #[cfg(windows)]
    {
        Some(fluent_card(p).child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Devices, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("关闭窗口时收入托盘常驻", p))
                                .child(
                                    text("关闭主窗口时隐藏到系统托盘并保持在线，不退出应用。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(fluent_toggle_switch(
                    Some(SharedString::from("关闭窗口时收入托盘常驻")),
                    move || ui.close_to_tray.get(),
                    false,
                    true,
                    move |next| ui.set_close_to_tray(next),
                    p,
                )),
        ))
    }

    #[cfg(not(windows))]
    {
        let _ = (ui, p);
        None
    }
}

fn fluent_sync_card(ui: Ui, p: UiPalette) -> View {
    let paused = computed(move || ui.state.with(|s| s.network_paused));
    fluent_card(p).child(
        fluent_card_header_row()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(14.0))
                    .child(fluent_icon_slot(UiIcon::Network, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(fluent_card_title("后台保活与同步", p))
                            .child(
                                text(move || {
                                    if paused.get() {
                                        "联网协作已暂停，保留本机身份与配置，可随时恢复连接。"
                                    } else {
                                        "保持后台在线并自动同步成员设备协作通道。"
                                    }
                                })
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                            ),
                    ),
            )
            .child(fluent_toggle_switch(
                Some(SharedString::from("后台保活与同步")),
                move || !paused.get(),
                false,
                true,
                move |active| {
                    ui.send(if active {
                        Action::ResumeNetwork
                    } else {
                        Action::PauseNetwork
                    });
                },
                p,
            )),
    )
}

fn fluent_desktop_quit_card(ui: Ui, p: UiPalette) -> Option<AnyElement> {
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    {
        let mode = computed(move || ui.state.with(|s| s.runtime_mode.clone()));
        Some(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("应用生命周期", p))
                .child(fluent_card(p).child(dynamic(move || {
                    let blocker = ui.state.with(|s| s.desktop_exit_blocker());
                    let is_service = mode.get().is_service_attached();
                    let (detail, label) = if is_service {
                        (
                            "关闭桌面界面后，底层服务将继续保持基础连接；重新打开 MioCube 即恢复桌面应用。",
                            "退出应用",
                        )
                    } else {
                        ("停止本机节点并断开网络连接。", "退出 MioCube")
                    };
                    let btn = if blocker.is_some() {
                        crate::ui_kit::action_button_sm_disabled(label, ButtonVariant::Danger, p)
                    } else {
                        action_button_sm(label, ButtonVariant::Danger, p, move || ui.quit())
                    };
                    fluent_card_header_row()
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("退出应用", p))
                                .child(
                                    text(blocker.unwrap_or(detail))
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(btn)
                })))
                .into_element(),
        )
    }
    #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
    {
        let _ = (ui, p);
        None
    }
}

// ---------------------------------------------------------------------------
// Subpage 2: Advanced
// ---------------------------------------------------------------------------

fn advanced_page(ui: Ui, p: UiPalette) -> AnyElement {
    let relay_summary = relay_summary_memo(ui);
    let policy_summary = computed(move || {
        ui.state.with(|s| {
            let pol = s.effective_network_policy();
            if !pol.data_relays.iter().any(DataRelayRule::is_enabled) {
                return "仅直连".to_owned();
            }
            let custom_cnt = pol.custom_nodes.len()
                + pol
                    .data_relays
                    .iter()
                    .filter(|r| matches!(r, DataRelayRule::PreferredPeer { enabled: true, .. }))
                    .count();
            if custom_cnt > 0 {
                format!("自定义优先 ({custom_cnt})")
            } else {
                relay_summary.get()
            }
        })
    });

    view()
        .flex_col()
        .w_full()
        .gap(px(16.0))
        .child(
            text("这些选项面向远程开发与网络排障场景。开启后将在左侧导航栏显示对应工作区，或于窗口底部展示实时诊断状态条。")
                .text_size(px(13.0))
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("工作区透镜与调试", p))
                .child(
                    fluent_card_stack()
                        .child(fluent_card(p).child(
                            fluent_card_header_row()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(fluent_icon_slot(UiIcon::Terminal, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(fluent_card_title("远程开发", p))
                                                .child(
                                                    text("在左侧导航启用「远程开发」，管理远程终端、端口转发与本机开放端口。")
                                                        .text_size(px(12.0))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(fluent_toggle_switch(
                                    Some(SharedString::from("远程开发")),
                                    move || ui.dev_lens_enabled.get(),
                                    false,
                                    true,
                                    move |next| ui.set_dev_lens_enabled(next),
                                    p,
                                )),
                        ))
                        .child(fluent_card(p).child(
                            fluent_card_header_row()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(fluent_icon_slot(UiIcon::Server, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(fluent_card_title("虚拟私网", p))
                                                .child(
                                                    text("在左侧导航启用「虚拟私网」，管理私网设备、远端局域网与访问规则。")
                                                        .text_size(px(12.0))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(fluent_toggle_switch(
                                    Some(SharedString::from("虚拟私网")),
                                    move || ui.mesh_lens_enabled.get(),
                                    false,
                                    true,
                                    move |next| ui.set_mesh_lens_enabled(next),
                                    p,
                                )),
                        ))
                        .child(fluent_card(p).child(
                            fluent_card_header_row()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(fluent_icon_slot(UiIcon::Activity, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(fluent_card_title("开发者实时诊断条", p))
                                                .child(
                                                    text("在窗口底部显示单行连接状态条（服务状态、直连设备数、RTT、虚拟私网）。")
                                                        .text_size(px(12.0))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(fluent_toggle_switch(
                                    Some(SharedString::from("开发者实时诊断条")),
                                    move || ui.developer_debug.get(),
                                    false,
                                    true,
                                    move |next| ui.set_developer_debug(next),
                                    p,
                                )),
                        )),
                ),
        )
        .child(when(
            move || ui.dev_lens_enabled.get(),
            move || {
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .child(fluent_section_heading("终端偏好", p))
                    .child(fluent_card(p).child(
                        fluent_card_header_row()
                            .flex_wrap()
                            .child(
                                view()
                                    .flex_row()
                                    .flex_1()
                                    .min_w(px(200.0))
                                    .items_center()
                                    .gap(px(14.0))
                                    .child(fluent_icon_slot(UiIcon::Terminal, p))
                                    .child(
                                        view()
                                            .flex_col()
                                            .flex_1()
                                            .gap(px(2.0))
                                            .child(fluent_card_title("首选终端应用", p))
                                            .child(
                                                text("点击设备或 tmux 工作区时唤起的系统原生终端。")
                                                    .text_size(px(12.0))
                                                    .text_color(p.text_2),
                                            ),
                                    ),
                            )
                            .child(dynamic(move || {
                                let cur = ui.preferred_terminal.get();
                                TERMINAL_APP_OPTIONS.iter().fold(
                                    view().flex_row().flex_wrap().gap(px(6.0)),
                                    |row, (id, label)| {
                                        let active = cur == *id;
                                        let next_id = (*id).to_owned();
                                        row.child(action_button_xs(
                                            *label,
                                            if active {
                                                ButtonVariant::Primary
                                            } else {
                                                ButtonVariant::Secondary
                                            },
                                            p,
                                            move || ui.set_preferred_terminal(next_id.clone()),
                                        ))
                                    },
                                )
                            })),
                    ))
            },
        ))
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("网络与本机服务", p))
                .child(
                    fluent_card_stack()
                        .child(fluent_nav_card(
                            UiIcon::Cloud,
                            "接入策略",
                            "自定义中继与信令服务器、地址观测及本机网络选项",
                            move || policy_summary.get(),
                            move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Relay)),
                            p,
                        ))
                        .child(when(
                            move || ui.dev_lens_enabled.get() || ui.mesh_lens_enabled.get(),
                            move || {
                                fluent_nav_card(
                                    UiIcon::Lock,
                                    "开发与私网本机服务权限",
                                    "管理远程开发服务白名单与虚拟私网入站规则",
                                    || "查看".to_owned(),
                                    move || {
                                        ui.navigate(Route::SettingsPage(
                                            SettingsSheetPage::LocalServices,
                                        ));
                                    },
                                    p,
                                )
                            },
                        )),
                ),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 3: Backup
// ---------------------------------------------------------------------------

fn backup_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let send = ui.dispatch();
    let backup_open = signal(false);
    let recovery_export_open = signal(false);
    let verify_open = signal(false);
    let leave_confirm_open = signal(false);

    let holds_genesis = computed(move || state.with(|s| s.holds_genesis));
    let backup_state = computed(move || state.with(|s| s.backup_export.clone()));
    let local_device = computed(move || state.with(|s| s.devices.iter().find(|d| d.own).cloned()));

    let send_backup = send.clone();
    let send_recovery = send.clone();
    let send_verify = send.clone();

    let card_encrypted_backup = fluent_card(p)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::File, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(fluent_card_title("加密备份包", p))
                                .child(
                                    text("使用口令加密导出本机身份与网络状态，用于重装或迁移备份。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                )
                                .child(dynamic(move || backup_status_note(&backup_state.get(), p))),
                        ),
                )
                .child(dynamic(move || {
                    let running = secret_job_running(state);
                    action_button_sm(
                        if backup_open.get() { "收起" } else { "导出备份" },
                        if backup_open.get() {
                            ButtonVariant::Ghost
                        } else {
                            ButtonVariant::Secondary
                        },
                        p,
                        move || backup_open.set(!backup_open.get_untracked()),
                    )
                    .disabled(running)
                })),
        )
        .child(when(
            move || backup_open.get(),
            move || {
                fluent_expander_body(p).child(encrypted_backup_form(
                    state,
                    send_backup.clone(),
                    move || backup_open.set(false),
                    p,
                ))
            },
        ));

    let card_genesis = fluent_card(p)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Key, p))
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
                                        .gap(px(8.0))
                                        .child(fluent_card_title("创世凭证与离线恢复卡", p))
                                        .child(dynamic(move || {
                                            if holds_genesis.get() {
                                                badge("本机持有创世凭证", Tone::Blue, p)
                                            } else {
                                                badge("非创世保管设备", Tone::Neutral, p)
                                            }
                                        })),
                                )
                                .child(
                                    text("创世离线恢复卡用于极端故障下找回整个私有网管理权。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(when(holds_genesis, move || {
                    dynamic(move || {
                        action_button_sm(
                            if recovery_export_open.get() {
                                "收起"
                            } else {
                                "导出恢复卡"
                            },
                            if recovery_export_open.get() {
                                ButtonVariant::Ghost
                            } else {
                                ButtonVariant::Secondary
                            },
                            p,
                            move || {
                                recovery_export_open.set(!recovery_export_open.get_untracked())
                            },
                        )
                    })
                })),
        )
        .child(when(
            move || holds_genesis.get() && recovery_export_open.get(),
            move || {
                let dispatch = send_recovery.clone();
                fluent_expander_body(p).child(recovery_save_view(
                    state,
                    move |action| dispatch(action),
                    false,
                    p,
                ))
            },
        ));

    let card_verify = fluent_card(p)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Shield, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(fluent_card_title("校验离线恢复卡", p))
                                .child(
                                    text("支持校验加密恢复文件或纸质恢复卡，仅离线核对不改变当前身份。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                )
                                .child(verification_result_view(state, p)),
                        ),
                )
                .child(dynamic(move || {
                    let running = secret_job_running(state);
                    action_button_sm(
                        if verify_open.get() { "收起" } else { "开始校验" },
                        if verify_open.get() {
                            ButtonVariant::Ghost
                        } else {
                            ButtonVariant::Secondary
                        },
                        p,
                        move || verify_open.set(!verify_open.get_untracked()),
                    )
                    .disabled(running)
                })),
        )
        .child(when(
            move || verify_open.get(),
            move || {
                fluent_expander_body(p).child(segmented_verify_form(
                    state,
                    send_verify.clone(),
                    move || verify_open.set(false),
                    p,
                ))
            },
        ));

    let card_cli = fluent_card(p).child(
        view()
            .flex_col()
            .gap(px(6.0))
            .px(px(16.0))
            .py(px(14.0))
            .child(fluent_card_title("换新设备迁移、备份导入与密钥轮换", p))
            .child(
                text("当前桌面界面尚未开放备份导入、换机身份迁移与网络密钥轮换操作。如需执行这些管理操作，请在对应节点使用 miocube 命令行工具（CLI）。")
                    .text_size(px(12.0))
                    .text_color(p.text_2),
            )
            .child(dynamic(move || {
                local_device.get().map(|d| {
                    text(format!("本机节点 ID：{}", grouped_node_id(&d.id)))
                        .font_family("Consolas, monospace")
                        .text_size(px(11.5))
                        .text_color(p.text_3)
                })
            })),
    );

    let card_leave = when(
        move || local_device.with(Option::is_some),
        move || {
            let can_leave = computed(move || {
                local_device.with(|d| {
                    d.as_ref()
                        .is_some_and(|d| !d.administrator || holds_genesis.get())
                })
            });
            fluent_card(p)
                .border_color(p.red_border)
                .child(dynamic(move || {
                    if !leave_confirm_open.get() {
                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                fluent_card_header_row()
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .items_center()
                                            .gap(px(14.0))
                                            .child(fluent_icon_slot(UiIcon::Warning, p))
                                            .child(
                                                view()
                                                    .flex_col()
                                                    .flex_1()
                                                    .gap(px(2.0))
                                                    .child(
                                                        text("退出当前网络")
                                                            .text_size(px(14.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.red),
                                                    )
                                                    .child(
                                                        text("终止本机在当前私有网的成员资格并断开所有跨设备连接。")
                                                            .text_size(px(12.0))
                                                            .text_color(p.text_2),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        action_button_sm(
                                            "退出当前网络…",
                                            ButtonVariant::Danger,
                                            p,
                                            move || leave_confirm_open.set(true),
                                        )
                                        .disabled(!can_leave.get()),
                                    ),
                            )
                            .child(when(
                                move || !can_leave.get(),
                                move || {
                                    view().px(px(16.0)).pb(px(14.0)).child(inline_note(
                                        "管理员退出需要创世确认。本机未持有创世凭证，无法直接退出。",
                                        Tone::Amber,
                                        p,
                                    ))
                                },
                            ))
                            .into_element()
                    } else {
                        let local = local_device.get_untracked();
                        let requires_genesis = local.as_ref().is_some_and(|d| d.administrator);
                        view()
                            .flex_col()
                            .gap(px(12.0))
                            .p(px(16.0))
                            .bg(p.red_soft)
                            .child(inline_note(
                                if requires_genesis {
                                    "本机是管理员节点，退出将消耗一次创世确认并终止成员资格。若无其他保管设备，请务必先确认恢复卡可用。已保存的文件不受影响。"
                                } else {
                                    "退出后本机将终止当前网络的成员资格并断开连接，本地已保存的文件不会被删除。"
                                },
                                Tone::Red,
                                p,
                            ))
                            .child(
                                button_row()
                                    .justify_end()
                                    .child(action_button_sm(
                                        "取消",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || leave_confirm_open.set(false),
                                    ))
                                    .child(action_button_sm(
                                        if requires_genesis {
                                            "签名并确认退出"
                                        } else {
                                            "确认退出网络"
                                        },
                                        ButtonVariant::Danger,
                                        p,
                                        move || {
                                            leave_confirm_open.set(false);
                                            dispatch_leave_local_network(ui, false);
                                        },
                                    )),
                            )
                            .into_element()
                    }
                }))
        },
    );

    view()
        .flex_col()
        .w_full()
        .gap(px(16.0))
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("备份与恢复", p))
                .child(
                    fluent_card_stack()
                        .child(card_encrypted_backup)
                        .child(card_genesis)
                        .child(card_verify),
                ),
        )
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("迁移与管理", p))
                .child(fluent_card_stack().child(card_cli).child(card_leave)),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 4: Relay / RelayFromDiag (`接入策略` - NetworkAccessPolicy)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
struct RelayPeerCandidate {
    key: VerifyingKeyId,
    name: String,
    short_id: String,
    status_label: String,
    online: bool,
}

fn parse_peer_verifying_key(id: &str) -> Option<VerifyingKeyId> {
    let trimmed = id.trim();
    trimmed.parse::<VerifyingKeyId>().ok().or_else(|| {
        trimmed
            .parse::<NodeId>()
            .ok()
            .map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()))
    })
}

fn url_eq_canonical(a: &str, b: &str) -> bool {
    a.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

fn short_host_from_url(url: &str) -> String {
    let stripped = url
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| url.trim());
    let host_port = stripped
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(stripped)
        .trim();
    if host_port.is_empty() {
        "自定义服务器".to_owned()
    } else {
        host_port.to_owned()
    }
}

fn infer_default_caps(url: &str) -> (bool, bool, bool) {
    let low = url.trim().to_ascii_lowercase();
    if low.starts_with("stun://") {
        (false, false, true)
    } else if low.starts_with("mqtt://")
        || low.starts_with("mqtts://")
        || low.starts_with("irc://")
        || low.starts_with("ircs://")
    {
        (false, true, false)
    } else if low.contains("obs") && !low.contains("relay") {
        (false, false, true)
    } else {
        (true, true, false)
    }
}

fn infer_signaling_kind(url: &str) -> SignalingTransportKind {
    let low = url.trim().to_ascii_lowercase();
    if low.starts_with("mqtt://") || low.starts_with("mqtts://") {
        SignalingTransportKind::Mqtt
    } else if low.starts_with("irc://") || low.starts_with("ircs://") {
        SignalingTransportKind::Irc
    } else {
        SignalingTransportKind::IrohRelay
    }
}

fn infer_observation_kind(url: &str) -> ObservationTransportKind {
    let low = url.trim().to_ascii_lowercase();
    if low.starts_with("stun://") {
        ObservationTransportKind::Stun
    } else {
        ObservationTransportKind::HttpsObserve
    }
}

fn is_official_signaling_url(url: &str) -> bool {
    url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL)
        || url_eq_canonical(url, OFFICIAL_MQTT_SIGNALING_URL)
        || url_eq_canonical(url, OFFICIAL_IRC_SIGNALING_URL)
}

fn is_official_observation_url(url: &str) -> bool {
    url_eq_canonical(url, OFFICIAL_HTTPS_OBSERVER_URL)
        || url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL)
        || url_eq_canonical(url, OFFICIAL_CLOUDFLARE_STUN_URL)
}

fn policy_validation_message(err: NetworkPolicyValidationError) -> &'static str {
    match err {
        NetworkPolicyValidationError::AllSignalingDisabled => "至少需保留一条启用的信令通道",
        NetworkPolicyValidationError::TooManyCustomNodes => "自定义服务器数量已超出上限",
        NetworkPolicyValidationError::TooManyRules => "单张策略表的规则数量已超出上限",
        NetworkPolicyValidationError::DuplicateOrEmptyNodeId => "自定义服务器标识不能为空或重复",
        NetworkPolicyValidationError::InvalidNodeUrl => {
            "自定义服务器地址无效（不可包含查询参数或 # 片段）"
        }
        NetworkPolicyValidationError::InvalidRuleUrl => "策略表规则地址无效",
        NetworkPolicyValidationError::EmptyAuthToken => "访问密钥不可为空白字符",
    }
}

fn relay_auth_outcome_view(outcome: Option<RelayAuthProbeOutcome>) -> (&'static str, Tone) {
    match outcome {
        Some(RelayAuthProbeOutcome::Authenticated) => ("鉴权通过", Tone::Green),
        Some(RelayAuthProbeOutcome::OpenNoTokenRequired) => ("开放节点（无需密钥）", Tone::Green),
        Some(RelayAuthProbeOutcome::AuthDenied) => ("密钥被拒绝（鉴权失败）", Tone::Red),
        Some(RelayAuthProbeOutcome::Unreachable) => ("节点不可达", Tone::Red),
        Some(RelayAuthProbeOutcome::NotIrohRelay) => ("非 Iroh 中继节点", Tone::Neutral),
        None => ("探测完成", Tone::Blue),
    }
}

fn custom_node_display_name(nodes: &[CustomNodeSpec], url: &str) -> String {
    nodes
        .iter()
        .find(|n| url_eq_canonical(&n.url, url))
        .and_then(|n| {
            n.label
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| short_host_from_url(url))
}

fn remove_non_official_rules_for_url(policy: &mut NetworkAccessPolicy, target_url: &str) {
    if !url_eq_canonical(target_url, OFFICIAL_IROH_RELAY_URL) {
        policy.data_relays.retain(|rule| {
            !matches!(
                rule,
                DataRelayRule::ExternalRelay { url, .. } if url_eq_canonical(url, target_url)
            )
        });
    }
    if !is_official_signaling_url(target_url) {
        policy.signaling.retain(|rule| {
            !rule
                .url
                .as_deref()
                .is_some_and(|url| url_eq_canonical(url, target_url))
        });
    }
    if !is_official_observation_url(target_url) {
        policy
            .observation
            .retain(|rule| !url_eq_canonical(&rule.url, target_url));
    }
}

fn sync_custom_node_rules(
    policy: &mut NetworkAccessPolicy,
    old_url: Option<&str>,
    new_url: &str,
    caps: &BTreeSet<CustomNodeCapability>,
) {
    if let Some(prev) = old_url
        && !url_eq_canonical(prev, new_url)
    {
        remove_non_official_rules_for_url(policy, prev);
    }

    if caps.contains(&CustomNodeCapability::DataRelay) {
        let exists = policy.data_relays.iter().any(|rule| {
            matches!(
                rule,
                DataRelayRule::ExternalRelay { url, .. } if url_eq_canonical(url, new_url)
            )
        });
        if !exists {
            let insert_at = policy
                .data_relays
                .iter()
                .take_while(|rule| matches!(rule, DataRelayRule::PreferredPeer { .. }))
                .count();
            policy.data_relays.insert(
                insert_at,
                DataRelayRule::ExternalRelay {
                    url: new_url.to_owned(),
                    enabled: true,
                },
            );
        }
    } else if !url_eq_canonical(new_url, OFFICIAL_IROH_RELAY_URL) {
        policy.data_relays.retain(|rule| {
            !matches!(
                rule,
                DataRelayRule::ExternalRelay { url, .. } if url_eq_canonical(url, new_url)
            )
        });
    }

    if caps.contains(&CustomNodeCapability::Signaling) {
        let kind = infer_signaling_kind(new_url);
        if let Some(rule) = policy.signaling.iter_mut().find(|rule| {
            rule.url
                .as_deref()
                .is_some_and(|url| url_eq_canonical(url, new_url))
        }) {
            rule.kind = kind;
        } else {
            policy.signaling.insert(
                0,
                SignalingRule {
                    kind,
                    url: Some(new_url.to_owned()),
                    enabled: true,
                },
            );
        }
    } else if !is_official_signaling_url(new_url) {
        policy.signaling.retain(|rule| {
            !rule
                .url
                .as_deref()
                .is_some_and(|url| url_eq_canonical(url, new_url))
        });
    }

    if caps.contains(&CustomNodeCapability::Observation) {
        let kind = infer_observation_kind(new_url);
        if let Some(rule) = policy
            .observation
            .iter_mut()
            .find(|rule| url_eq_canonical(&rule.url, new_url))
        {
            rule.kind = kind;
        } else {
            policy.observation.insert(
                0,
                ObservationRule {
                    kind,
                    url: new_url.to_owned(),
                    enabled: true,
                },
            );
        }
    } else if !is_official_observation_url(new_url) {
        policy
            .observation
            .retain(|rule| !url_eq_canonical(&rule.url, new_url));
    }
}

fn remove_custom_node_from_policy(policy: &mut NetworkAccessPolicy, node_id: &str) {
    let removed_url = policy
        .custom_nodes
        .iter()
        .find(|n| n.id == node_id)
        .map(|n| n.url.clone());
    policy.custom_nodes.retain(|n| n.id != node_id);
    if let Some(url) = removed_url {
        let still_referenced = policy
            .custom_nodes
            .iter()
            .any(|n| url_eq_canonical(&n.url, &url));
        if !still_referenced {
            remove_non_official_rules_for_url(policy, &url);
        }
    }
}

fn next_custom_node_id(nodes: &[CustomNodeSpec]) -> String {
    let mut seq = 1usize;
    loop {
        let candidate = format!("node-{seq}");
        if !nodes.iter().any(|n| n.id == candidate) {
            return candidate;
        }
        seq += 1;
    }
}

fn move_rule_item<T>(items: &mut [T], idx: usize, delta: isize) {
    let target = idx as isize + delta;
    if target >= 0 && (target as usize) < items.len() {
        items.swap(idx, target as usize);
    }
}

fn fluent_reorder_controls(
    idx: usize,
    len: usize,
    on_up: impl Fn() + 'static,
    on_down: impl Fn() + 'static,
    p: UiPalette,
) -> Option<View> {
    if len < 2 {
        return None;
    }
    let up_disabled = idx == 0;
    let down_disabled = idx + 1 >= len;
    let arrow_btn = |glyph: &'static str,
                     a11y: &'static str,
                     disabled: bool,
                     on_press: Rc<dyn Fn()>| {
        button()
            .accessibility_label(Some(SharedString::from(a11y)))
            .disabled(disabled)
            .disabled_style(|s| s.opacity(0.35))
            .size(px(26.0))
            .rounded(px(4.0))
            .bg(p.bg_subtle)
            .border_1()
            .border_color(p.border)
            .items_center()
            .justify_center()
            .when(!disabled, |b| b.hover(move |s| s.bg(p.bg_hover)))
            .on_press(move || {
                if !disabled {
                    on_press();
                }
            })
            .child(
                text(glyph)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_1),
            )
    };
    Some(
        view()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .child(arrow_btn("↑", "上移优先级", up_disabled, Rc::new(on_up)))
            .child(arrow_btn("↓", "下移优先级", down_disabled, Rc::new(on_down))),
    )
}

fn fluent_cap_toggle_chip(
    label: &'static str,
    checked: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let checked = Rc::new(checked);
    let c_bg = checked.clone();
    let c_bd = checked.clone();
    let c_fg = checked.clone();
    let c_txt = checked;
    button()
        .accessibility_label(Some(SharedString::from(label)))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(4.0))
        .border_1()
        .bg(move || if c_bg() { p.accent_soft } else { p.bg_subtle })
        .border_color(move || if c_bd() { p.accent_border } else { p.border })
        .hover(move |s| s.bg(p.bg_hover))
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(move || {
                if c_txt() {
                    format!("✓ {label}")
                } else {
                    label.to_owned()
                }
            })
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || if c_fg() { p.accent_ink } else { p.text_2 }),
        )
        .into_element()
}

fn relay_page(ui: Ui, p: UiPalette, relay_dirty_out: Signal<bool>) -> AnyElement {
    let state = ui.state;
    let committed_dto = computed(move || state.with(|s| s.effective_network_policy()));
    let editable_by_local = computed(move || committed_dto.with(|d| d.editable_by_local));
    let draft = signal(state.with_untracked(|s| s.editable_network_policy()));
    let last_synced_dto = signal(state.with_untracked(|s| s.effective_network_policy()));
    let saved_token_ids: Signal<BTreeSet<String>> = signal(state.with_untracked(|s| {
        s.effective_network_policy()
            .custom_nodes
            .into_iter()
            .filter(|n| n.has_auth_token)
            .map(|n| n.id)
            .collect()
    }));

    let is_dirty = computed(move || {
        let current = draft.get();
        let baseline = state.with(|s| s.editable_network_policy());
        current != baseline
    });
    effect(move || {
        relay_dirty_out.set(is_dirty.get());
    });

    effect(move || {
        let next = committed_dto.get();
        if next != last_synced_dto.get_untracked() {
            last_synced_dto.set(next.clone());
            // Never clobber unsaved local edits when background status refreshes.
            if !is_dirty.get_untracked() {
                saved_token_ids.set(
                    next.custom_nodes
                        .iter()
                        .filter(|n| n.has_auth_token)
                        .map(|n| n.id.clone())
                        .collect(),
                );
                draft.set(state.with_untracked(|s| s.editable_network_policy()));
            }
        }
    });

    let validation = computed(move || draft.with(NetworkAccessPolicy::validate));
    let all_relays_disabled = computed(move || {
        draft.with(|pol| !pol.data_relays.iter().any(DataRelayRule::is_enabled))
    });
    let all_signaling_disabled = computed(move || {
        draft.with(|pol| !pol.signaling.iter().any(|rule| rule.enabled))
    });
    let all_observation_disabled = computed(move || {
        draft.with(|pol| !pol.observation.iter().any(|rule| rule.enabled))
    });

    // Add / Edit Custom Node ContentDialog state (kept stable so inputs never lose focus)
    let node_modal_open = signal(false);
    let node_editing_id = signal(None::<String>);
    let node_has_existing_token = signal(false);
    let node_url_input = signal(String::new());
    let node_token_input = signal_with(LocalApiSecret::default(), SignalEquals::Never);
    let node_label_input = signal(String::new());
    let node_cap_relay = signal(true);
    let node_cap_signal = signal(true);
    let node_cap_obs = signal(false);
    let node_modal_notice = signal(None::<(Tone, String)>);
    let last_applied_probe = signal(None::<CustomNodeProbeResult>);

    // Preferred Peer ContentDialog state
    let peers_modal_open = signal(false);

    // Auto-apply probe-detected capabilities once per new Ready probe result
    effect(move || {
        let probe_state = state.with(|s| s.custom_node_probe.clone());
        if node_modal_open.get_untracked()
            && let CustomNodeProbeUiState::Ready(res) = probe_state
            && last_applied_probe.get_untracked().as_ref() != Some(&res)
        {
            last_applied_probe.set(Some(res.clone()));
            if !res.detected_capabilities.is_empty() {
                node_cap_relay.set(
                    res.detected_capabilities
                        .contains(&CustomNodeCapability::DataRelay),
                );
                node_cap_signal.set(
                    res.detected_capabilities
                        .contains(&CustomNodeCapability::Signaling),
                );
                node_cap_obs.set(
                    res.detected_capabilities
                        .contains(&CustomNodeCapability::Observation),
                );
            }
        }
    });

    let close_node_modal = move || {
        node_modal_open.set(false);
        node_editing_id.set(None);
        node_has_existing_token.set(false);
        node_token_input.set(LocalApiSecret::default());
        node_modal_notice.set(None);
        last_applied_probe.set(None);
        ui.send(Action::ClearCustomNodeProbe);
    };

    let open_add_node_modal = move || {
        node_editing_id.set(None);
        node_has_existing_token.set(false);
        node_url_input.set(String::new());
        node_token_input.set(LocalApiSecret::default());
        node_label_input.set(String::new());
        node_cap_relay.set(true);
        node_cap_signal.set(true);
        node_cap_obs.set(false);
        node_modal_notice.set(None);
        last_applied_probe.set(None);
        ui.send(Action::ClearCustomNodeProbe);
        node_modal_open.set(true);
    };

    let open_edit_node_modal = move |spec: CustomNodeSpec, has_token: bool| {
        node_editing_id.set(Some(spec.id));
        node_has_existing_token.set(has_token);
        node_url_input.set(spec.url);
        node_token_input.set(LocalApiSecret::default());
        node_label_input.set(spec.label.unwrap_or_default());
        node_cap_relay.set(spec.capabilities.contains(&CustomNodeCapability::DataRelay));
        node_cap_signal.set(spec.capabilities.contains(&CustomNodeCapability::Signaling));
        node_cap_obs.set(
            spec.capabilities
                .contains(&CustomNodeCapability::Observation),
        );
        node_modal_notice.set(None);
        last_applied_probe.set(None);
        ui.send(Action::ClearCustomNodeProbe);
        node_modal_open.set(true);
    };

    // Eligible formal members for PreferredPeer picker
    let peer_candidates = computed(move || {
        state.with(|s| {
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            let routes = {
                let labels = s
                    .devices
                    .iter()
                    .filter_map(|d| Some((d.id.parse::<NodeId>().ok()?, device_name(d))))
                    .collect();
                s.links.card_routes(&labels)
            };
            s.devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| {
                    let key = parse_peer_verifying_key(&d.id)?;
                    #[cfg(any(
                        windows,
                        target_os = "android",
                        test,
                        not(feature = "host-runtime")
                    ))]
                    let (online, status_label) = {
                        let route = d
                            .id
                            .parse::<NodeId>()
                            .ok()
                            .and_then(|nid| routes.get(&nid).cloned());
                        match route {
                            Some(r) if r != "当前无连接" => (true, format!("在线 · {r}")),
                            _ => (false, "当前离线".to_owned()),
                        }
                    };
                    #[cfg(not(any(
                        windows,
                        target_os = "android",
                        test,
                        not(feature = "host-runtime")
                    )))]
                    let (online, status_label) = (true, "正式成员".to_owned());
                    Some(RelayPeerCandidate {
                        key,
                        name: device_name(d),
                        short_id: crate::short_id(&d.id).to_owned(),
                        status_label,
                        online,
                    })
                })
                .collect::<Vec<_>>()
        })
    });

    // 1. Genesis Authority Banner
    let authority_banner = dynamic(move || {
        let editable = editable_by_local.get();
        if editable {
            let dirty = is_dirty.get();
            let val = validation.get();
            let can_save = val.is_ok();
            let rev = committed_dto.with(|d| d.revision);
            view()
                .flex_col()
                .w_full()
                .gap(px(8.0))
                .child(fluent_card(p).child(
                    fluent_card_header_row()
                        .flex_wrap()
                        .child(
                            view()
                                .flex_row()
                                .flex_1()
                                .min_w(px(220.0))
                                .items_center()
                                .gap(px(14.0))
                                .child(fluent_icon_slot(UiIcon::Shield, p))
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(2.0))
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(8.0))
                                                .child(fluent_card_title("团队接入策略", p))
                                                .child(badge("创始设备可编辑", Tone::Blue, p))
                                                .child(dirty.then(|| {
                                                    badge("有未保存更改", Tone::Amber, p)
                                                })),
                                        )
                                        .child(
                                            text(if dirty {
                                                "修改完成后点击「保存策略」生效并同步至全网成员。".to_owned()
                                            } else if rev > 0 {
                                                format!("当前生效版本 v{rev} · 默认始终优先建立端到端加密 P2P 直连。")
                                            } else {
                                                "使用官方默认接入策略 · 默认始终优先建立端到端加密 P2P 直连。".to_owned()
                                            })
                                            .text_size(px(12.0))
                                            .text_color(p.text_2),
                                        ),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(action_button_sm(
                                    "恢复官方默认",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        // Decision 3A: reset local draft only; commit on "保存策略".
                                        draft.set(NetworkAccessPolicy::default_official());
                                        saved_token_ids.set(BTreeSet::new());
                                    },
                                ))
                                .child(action_button(
                                    "保存策略",
                                    ButtonVariant::Primary,
                                    can_save,
                                    move || {
                                        let current = draft.get_untracked();
                                        if current.validate().is_ok() {
                                            ui.send(Action::SaveNetworkPolicy {
                                                policy: current,
                                                confirmation: None,
                                            });
                                        }
                                    },
                                    p,
                                )),
                        ),
                ))
                .child(val.err().map(|err| {
                    inline_note(policy_validation_message(err), Tone::Red, p)
                }))
                .into_element()
        } else {
            fluent_card(p)
                .child(
                    fluent_card_header_row().child(
                        view()
                            .flex_row()
                            .flex_1()
                            .min_w(px(0.0))
                            .items_center()
                            .gap(px(14.0))
                            .child(fluent_icon_slot(UiIcon::Lock, p))
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(2.0))
                                    .child(fluent_card_title(
                                        "仅创始设备可修改团队接入策略",
                                        p,
                                    ))
                                    .child(
                                        text("当前以只读方式展示已同步的团队策略；下方的「本机网络选项」仍可在本机独立调整。")
                                            .text_size(px(12.0))
                                            .text_color(p.text_2),
                                    ),
                            ),
                    ),
                )
                .into_element()
        }
    });

    // 2. Custom Nodes Card (`自定义服务器`)
    let custom_nodes_section = view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(fluent_section_header(
            "自定义服务器",
            "添加自建中继、信令或地址观测节点后，自动加入对应优先级表。",
            None,
            p,
        ))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let nodes = draft.with(|pol| pol.custom_nodes.clone());
            let token_ids = saved_token_ids.get();

            let mut card = fluent_card(p).child(
                fluent_card_header_row()
                    .child(
                        view()
                            .flex_row()
                            .flex_1()
                            .min_w(px(0.0))
                            .items_center()
                            .gap(px(14.0))
                            .child(fluent_icon_slot(UiIcon::Server, p))
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(2.0))
                                    .child(fluent_card_title("自定义节点列表", p))
                                    .child(
                                        text(if nodes.is_empty() {
                                            "尚未添加自定义服务器，当前仅使用官方默认基础设施。"
                                                .to_owned()
                                        } else {
                                            format!(
                                                "已配置 {} 台自定义服务器（密钥已脱敏保存）。",
                                                nodes.len()
                                            )
                                        })
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                    ),
                            ),
                    )
                    .child(editable.then(|| {
                        action_button_sm(
                            "添加服务器…",
                            ButtonVariant::Secondary,
                            p,
                            move || open_add_node_modal(),
                        )
                    })),
            );

            if !nodes.is_empty() {
                let mut rows = view().flex_col().w_full().bg(p.bg_subtle);
                for node in nodes {
                    let has_token = node.auth_token.is_some() || token_ids.contains(&node.id);
                    let display = node
                        .label
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| short_host_from_url(&node.url));
                    let mut chips = view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0));
                    if has_token {
                        chips = chips.child(badge("已配置密钥", Tone::Blue, p));
                    }
                    if node.capabilities.contains(&CustomNodeCapability::DataRelay) {
                        chips = chips.child(badge("数据中继", Tone::Neutral, p));
                    }
                    if node.capabilities.contains(&CustomNodeCapability::Signaling) {
                        chips = chips.child(badge("信令", Tone::Neutral, p));
                    }
                    if node
                        .capabilities
                        .contains(&CustomNodeCapability::Observation)
                    {
                        chips = chips.child(badge("地址观测", Tone::Neutral, p));
                    }

                    let edit_spec = node.clone();
                    let remove_id = node.id.clone();
                    rows = rows.child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .pl(px(48.0))
                            .pr(px(16.0))
                            .py(px(10.0))
                            .border_t_1()
                            .border_t_color(p.border)
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(200.0))
                                    .gap(px(4.0))
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                text(display)
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text_1),
                                            )
                                            .child(chips),
                                    )
                                    .child(
                                        text(node.url.clone())
                                            .font_family("Consolas, monospace")
                                            .text_size(px(11.5))
                                            .text_color(p.text_2),
                                    ),
                            )
                            .child(editable.then(|| {
                                view()
                                    .flex_row()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(action_button_xs(
                                        "编辑",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || open_edit_node_modal(edit_spec.clone(), has_token),
                                    ))
                                    .child(action_button_xs(
                                        "移除",
                                        ButtonVariant::Ghost,
                                        p,
                                        move || {
                                            let id = remove_id.clone();
                                            draft.update(|pol| {
                                                remove_custom_node_from_policy(pol, &id);
                                            });
                                            saved_token_ids.update(|ids| {
                                                ids.remove(&id);
                                            });
                                        },
                                    ))
                            })),
                    );
                }
                card = card.child(rows);
            }
            card.into_element()
        }));

    // 3. Priority Table 1: Data Relay (`数据中继`)
    let data_relay_section = view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let preferred_cnt = draft.with(|pol| {
                pol.data_relays
                    .iter()
                    .filter(|r| matches!(r, DataRelayRule::PreferredPeer { .. }))
                    .count()
            });
            let right_btn = editable.then(|| {
                let label = if preferred_cnt > 0 {
                    format!("优先中继节点 ({preferred_cnt})")
                } else {
                    "指定优先中继节点…".to_owned()
                };
                action_button_sm(label, ButtonVariant::Secondary, p, move || {
                    peers_modal_open.set(true);
                })
                .into_element()
            });
            fluent_section_header(
                "数据中继",
                "无法直连时按顺序加密中继通信数据，中继节点无法解密内容。",
                right_btn,
                p,
            )
            .into_element()
        }))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let pol = draft.get();
            let peers = peer_candidates.get();
            let len = pol.data_relays.len();
            let mut stack = fluent_card_stack();

            for (idx, rule) in pol.data_relays.iter().enumerate() {
                let enabled = rule.is_enabled();
                let (icon, title, tag, subtitle) = match rule {
                    DataRelayRule::PreferredPeer { peer, .. } => {
                        let peer_name = peers
                            .iter()
                            .find(|cand| cand.key == *peer)
                            .map(|cand| cand.name.clone())
                            .unwrap_or_else(|| {
                                let raw = peer.to_string();
                                crate::short_id(&raw).to_owned()
                            });
                        (
                            UiIcon::Devices,
                            peer_name,
                            Some(("优先中继节点", Tone::Blue)),
                            "指定正式成员优先协助中继".to_owned(),
                        )
                    }
                    DataRelayRule::MemberOpportunistic { .. } => (
                        UiIcon::Network,
                        "成员协助中继".to_owned(),
                        Some(("内置", Tone::Neutral)),
                        "通过其他在线正式成员自动中继，不经外部服务器".to_owned(),
                    ),
                    DataRelayRule::ExternalRelay { url, .. } => {
                        if url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("官方", Tone::Neutral)),
                                "HTTPS 中继 · Iroh 官方公共节点".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义", Tone::Blue)),
                                url.clone(),
                            )
                        }
                    }
                };

                let a11y = format!("启用数据中继 {title}");
                let mut trailing = view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(10.0));
                if editable {
                    trailing = trailing
                        .child(fluent_reorder_controls(
                            idx,
                            len,
                            move || draft.update(|pol| move_rule_item(&mut pol.data_relays, idx, -1)),
                            move || draft.update(|pol| move_rule_item(&mut pol.data_relays, idx, 1)),
                            p,
                        ))
                        .child(fluent_toggle_switch(
                            Some(SharedString::from(a11y)),
                            move || enabled,
                            false,
                            true,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(entry) = pol.data_relays.get_mut(idx) {
                                        match entry {
                                            DataRelayRule::PreferredPeer { enabled, .. }
                                            | DataRelayRule::ExternalRelay { enabled, .. }
                                            | DataRelayRule::MemberOpportunistic { enabled } => {
                                                *enabled = next;
                                            }
                                        }
                                    }
                                });
                            },
                            p,
                        ));
                } else {
                    trailing = trailing.child(
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    );
                }

                stack = stack.child(
                    fluent_card(p)
                        .when(!enabled, |c| c.opacity(0.68))
                        .child(
                            fluent_card_header_row()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(fluent_icon_slot(icon, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .gap(px(8.0))
                                                        .child(
                                                            text(title)
                                                                .text_size(px(14.0))
                                                                .font_weight(FontWeight::NORMAL)
                                                                .text_color(p.text_1),
                                                        )
                                                        .child(tag.map(|(lbl, tone)| {
                                                            badge(lbl, tone, p)
                                                        })),
                                                )
                                                .child(
                                                    text(subtitle)
                                                        .text_size(px(12.0))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(trailing),
                        ),
                );
            }
            stack.into_element()
        }))
        .child(when(
            move || all_relays_disabled.get(),
            move || {
                inline_note(
                    "已关闭所有数据中继（仅直连模式），严格 NAT 网络下可能无法连通。",
                    Tone::Amber,
                    p,
                )
            },
        ));

    // 4. Priority Table 2: Signaling (`信令与发现`)
    let signaling_section = view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(fluent_section_header(
            "信令与发现",
            "建立直连前按顺序交换加密地址信令，不传输业务数据。",
            None,
            p,
        ))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let pol = draft.get();
            let len = pol.signaling.len();
            let mut stack = fluent_card_stack();

            for (idx, rule) in pol.signaling.iter().enumerate() {
                let enabled = rule.enabled;
                let (icon, title, tag, subtitle) = match rule.kind {
                    SignalingTransportKind::MemberRelay => (
                        UiIcon::Devices,
                        "成员中继信令".to_owned(),
                        Some(("内置", Tone::Neutral)),
                        "经由在线正式成员协助交换打洞信令".to_owned(),
                    ),
                    SignalingTransportKind::IrohRelay => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IROH_RELAY_URL);
                        if url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("官方", Tone::Neutral)),
                                "HTTPS 信令 · Iroh 官方节点".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义", Tone::Blue)),
                                url.to_owned(),
                            )
                        }
                    }
                    SignalingTransportKind::Mqtt => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_MQTT_SIGNALING_URL);
                        if url_eq_canonical(url, OFFICIAL_MQTT_SIGNALING_URL) {
                            (
                                UiIcon::Network,
                                "broker.emqx.io".to_owned(),
                                Some(("官方 MQTT 备份", Tone::Neutral)),
                                "MQTTS 加密信令备份通道".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义 MQTT", Tone::Blue)),
                                url.to_owned(),
                            )
                        }
                    }
                    SignalingTransportKind::Irc => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IRC_SIGNALING_URL);
                        if url_eq_canonical(url, OFFICIAL_IRC_SIGNALING_URL) {
                            (
                                UiIcon::Link,
                                "irc.ergo.chat".to_owned(),
                                Some(("官方 IRC 备份", Tone::Neutral)),
                                "IRCS 加密信令备份通道".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义 IRC", Tone::Blue)),
                                url.to_owned(),
                            )
                        }
                    }
                };

                let a11y = format!("启用信令通道 {title}");
                let mut trailing = view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(10.0));
                if editable {
                    trailing = trailing
                        .child(fluent_reorder_controls(
                            idx,
                            len,
                            move || draft.update(|pol| move_rule_item(&mut pol.signaling, idx, -1)),
                            move || draft.update(|pol| move_rule_item(&mut pol.signaling, idx, 1)),
                            p,
                        ))
                        .child(fluent_toggle_switch(
                            Some(SharedString::from(a11y)),
                            move || enabled,
                            false,
                            true,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(entry) = pol.signaling.get_mut(idx) {
                                        entry.enabled = next;
                                    }
                                });
                            },
                            p,
                        ));
                } else {
                    trailing = trailing.child(
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    );
                }

                stack = stack.child(
                    fluent_card(p)
                        .when(!enabled, |c| c.opacity(0.68))
                        .child(
                            fluent_card_header_row()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(fluent_icon_slot(icon, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .gap(px(8.0))
                                                        .child(
                                                            text(title)
                                                                .text_size(px(14.0))
                                                                .font_weight(FontWeight::NORMAL)
                                                                .text_color(p.text_1),
                                                        )
                                                        .child(tag.map(|(lbl, tone)| {
                                                            badge(lbl, tone, p)
                                                        })),
                                                )
                                                .child(
                                                    text(subtitle)
                                                        .text_size(px(12.0))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(trailing),
                        ),
                );
            }
            stack.into_element()
        }))
        .child(when(
            move || all_signaling_disabled.get(),
            move || {
                view()
                    .flex_row()
                    .flex_wrap()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(4.0))
                    .bg(p.red_soft)
                    .border_1()
                    .border_color(p.red_border)
                    .child(
                        text("至少需保留一条启用的信令通道")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.red_ink),
                    )
                    .child(when(
                        move || editable_by_local.get(),
                        move || {
                            action_button_xs(
                                "恢复默认信令",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    draft.update(|pol| {
                                        for rule in &mut pol.signaling {
                                            if rule.kind == SignalingTransportKind::IrohRelay
                                                || rule.kind == SignalingTransportKind::Mqtt
                                            {
                                                rule.enabled = true;
                                            }
                                        }
                                        if !pol.signaling.iter().any(|r| r.enabled)
                                            && let Some(first) = pol.signaling.first_mut()
                                        {
                                            first.enabled = true;
                                        }
                                    });
                                },
                            )
                        },
                    ))
            },
        ));

    // 5. Priority Table 3: Observation (`地址观测`)
    let observation_section = view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(fluent_section_header(
            "地址观测",
            "检测公网出口地址与 NAT 端口映射，用于建立跨网直连。",
            None,
            p,
        ))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let pol = draft.get();
            let len = pol.observation.len();
            let mut stack = fluent_card_stack();

            for (idx, rule) in pol.observation.iter().enumerate() {
                let enabled = rule.enabled;
                let (icon, title, tag, subtitle) = match rule.kind {
                    ObservationTransportKind::HttpsObserve => {
                        if url_eq_canonical(&rule.url, OFFICIAL_HTTPS_OBSERVER_URL) {
                            (
                                UiIcon::Shield,
                                "observe.jasper1024.com".to_owned(),
                                Some(("官方 #1", Tone::Blue)),
                                "HTTPS 加密观测 · 优先保护外网地址探测".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, &rule.url),
                                Some(("自定义 HTTPS", Tone::Blue)),
                                rule.url.clone(),
                            )
                        }
                    }
                    ObservationTransportKind::IrohQad => {
                        if url_eq_canonical(&rule.url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Activity,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("官方 QUIC 观测", Tone::Neutral)),
                                "QUIC 加密地址观测 · Iroh 官方节点".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, &rule.url),
                                Some(("自定义 QUIC 观测", Tone::Blue)),
                                rule.url.clone(),
                            )
                        }
                    }
                    ObservationTransportKind::Stun => {
                        if url_eq_canonical(&rule.url, OFFICIAL_CLOUDFLARE_STUN_URL) {
                            (
                                UiIcon::Cloud,
                                "stun.cloudflare.com".to_owned(),
                                Some(("官方 STUN", Tone::Neutral)),
                                "Cloudflare STUN 标准地址观测".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, &rule.url),
                                Some(("自定义 STUN", Tone::Blue)),
                                rule.url.clone(),
                            )
                        }
                    }
                };

                let a11y = format!("启用地址观测 {title}");
                let mut trailing = view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(10.0));
                if editable {
                    trailing = trailing
                        .child(fluent_reorder_controls(
                            idx,
                            len,
                            move || {
                                draft.update(|pol| move_rule_item(&mut pol.observation, idx, -1))
                            },
                            move || {
                                draft.update(|pol| move_rule_item(&mut pol.observation, idx, 1))
                            },
                            p,
                        ))
                        .child(fluent_toggle_switch(
                            Some(SharedString::from(a11y)),
                            move || enabled,
                            false,
                            true,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(entry) = pol.observation.get_mut(idx) {
                                        entry.enabled = next;
                                    }
                                });
                            },
                            p,
                        ));
                } else {
                    trailing = trailing.child(
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    );
                }

                stack = stack.child(
                    fluent_card(p)
                        .when(!enabled, |c| c.opacity(0.68))
                        .child(
                            fluent_card_header_row()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(fluent_icon_slot(icon, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .gap(px(8.0))
                                                        .child(
                                                            text(title)
                                                                .text_size(px(14.0))
                                                                .font_weight(FontWeight::NORMAL)
                                                                .text_color(p.text_1),
                                                        )
                                                        .child(tag.map(|(lbl, tone)| {
                                                            badge(lbl, tone, p)
                                                        })),
                                                )
                                                .child(
                                                    text(subtitle)
                                                        .text_size(px(12.0))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(trailing),
                        ),
                );
            }
            stack.into_element()
        }))
        .child(when(
            move || all_observation_disabled.get(),
            move || {
                inline_note(
                    "已关闭所有地址观测，跨网直连率将下降（局域网直连不受影响）。",
                    Tone::Amber,
                    p,
                )
            },
        ));

    // 6. Local Network Options (`本机网络选项` - ALWAYS editable locally!)
    let local_prefs = computed(move || state.with(|s| s.effective_local_network_prefs()));
    let editing_port = signal(false);
    let port_draft = signal(state.with_untracked(|s| {
        s.effective_local_network_prefs()
            .listen_port
            .map(|n| n.to_string())
            .unwrap_or_default()
    }));
    let port_error = signal(None::<String>);

    effect(move || {
        let prefs = local_prefs.get();
        if !editing_port.get_untracked() {
            port_draft.set(
                prefs
                    .listen_port
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
            );
        }
    });

    let local_port_card = fluent_card(p)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Link, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("固定监听端口（UDP / TCP）", p))
                                .child(
                                    text("有公网 IP 或路由器端口映射时可固定端口；留空或填 0 为自动分配端口。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    let cur_port = local_prefs.get().listen_port;
                    let is_editing = editing_port.get();
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            text(match cur_port {
                                Some(port) => format!("端口 {port}"),
                                None => "自动分配端口".to_owned(),
                            })
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                        )
                        .child((!is_editing && cur_port.is_some()).then(|| {
                            action_button_sm("恢复自动", ButtonVariant::Ghost, p, move || {
                                let mut prefs: LocalNetworkPrefs =
                                    state.with_untracked(|s| s.effective_local_network_prefs());
                                prefs.listen_port = None;
                                port_draft.set(String::new());
                                port_error.set(None);
                                ui.send(Action::SaveLocalNetworkPrefs(prefs));
                            })
                        }))
                        .child(action_button_sm(
                            if is_editing { "收起" } else { "修改" },
                            if is_editing {
                                ButtonVariant::Ghost
                            } else {
                                ButtonVariant::Secondary
                            },
                            p,
                            move || {
                                let next = !editing_port.get_untracked();
                                if next {
                                    port_draft.set(
                                        local_prefs
                                            .get_untracked()
                                            .listen_port
                                            .map(|n| n.to_string())
                                            .unwrap_or_default(),
                                    );
                                    port_error.set(None);
                                }
                                editing_port.set(next);
                            },
                        ))
                })),
        )
        .child(when(
            move || editing_port.get(),
            move || {
                fluent_expander_body(p)
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                view().flex_1().min_w(px(220.0)).max_w(px(340.0)).child(
                                    style_input(input(), p)
                                        .label("本机固定监听端口")
                                        .placeholder("1–65535（UDP/TCP 共用），留空或填 0 自动分配")
                                        .value(move || port_draft.get())
                                        .on_change(move |v: &str| {
                                            port_draft.set(v.to_owned());
                                            port_error.set(None);
                                        }),
                                ),
                            )
                            .child(action_button_sm(
                                "保存端口",
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    let raw = port_draft.get_untracked();
                                    let trimmed = raw.trim();
                                    let parsed = if trimmed.is_empty() || trimmed == "0" {
                                        Ok(None)
                                    } else {
                                        trimmed.parse::<u16>().map(Some).map_err(|_| ())
                                    };
                                    match parsed {
                                        Ok(listen_port) => {
                                            let mut prefs = state.with_untracked(|s| {
                                                s.effective_local_network_prefs()
                                            });
                                            prefs.listen_port = listen_port;
                                            port_error.set(None);
                                            editing_port.set(false);
                                            ui.send(Action::SaveLocalNetworkPrefs(prefs));
                                        }
                                        Err(()) => {
                                            port_error.set(Some(
                                                "请输入 1–65535 之间的有效端口号，留空或填 0 表示自动分配。"
                                                    .to_owned(),
                                            ));
                                        }
                                    }
                                },
                            ))
                            .child(action_button_sm("取消", ButtonVariant::Secondary, p, move || {
                                port_error.set(None);
                                editing_port.set(false);
                            })),
                    )
                    .child(dynamic(move || {
                        port_error
                            .get()
                            .map(|err| inline_note(err, Tone::Red, p))
                    }))
            },
        ));

    let metered_relay_card = fluent_card(p).child(
        fluent_card_header_row()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(14.0))
                    .child(fluent_icon_slot(UiIcon::Activity, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(fluent_card_title("计量网络暂停成员中继", p))
                            .child(
                                text("当本机处于移动热点或按流量计费的网络时，暂停为其他成员转发中继流量。")
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            )
            .child(fluent_toggle_switch(
                Some(SharedString::from("计量网络暂停成员中继")),
                move || local_prefs.get().pause_member_relay_on_metered,
                false,
                true,
                move |next| {
                    let mut prefs: LocalNetworkPrefs =
                        state.with_untracked(|s| s.effective_local_network_prefs());
                    prefs.pause_member_relay_on_metered = next;
                    ui.send(Action::SaveLocalNetworkPrefs(prefs));
                },
                p,
            )),
    );

    let member_relay_card = if !member_relay_supported() {
        fluent_card(p).child(
            fluent_card_header_row().child(
                view()
                    .flex_row()
                    .flex_1()
                    .items_center()
                    .gap(px(14.0))
                    .child(fluent_icon_slot(UiIcon::Cloud, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .gap(px(2.0))
                            .child(fluent_card_title("允许本机临时协助转发", p))
                            .child(
                                text("当前宿主未开放成员数据中继控制。")
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            ),
        )
    } else {
        let status = member_relay_status_memo(ui);
        fluent_card(p).child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Cloud, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("允许本机临时协助转发", p))
                                .child(
                                    text(move || match status.get() {
                                        Some(Some(_)) => {
                                            "当其他成员设备直连受限时，允许借道本机转发加密数据。"
                                        }
                                        Some(None) => "本机资源策略已禁用成员协助转发。",
                                        None => "等待链路模块就绪后读取协助转发状态。",
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || match status.get() {
                    Some(Some(enabled)) => fluent_toggle_switch(
                        Some(SharedString::from("允许本机临时协助转发")),
                        move || enabled,
                        false,
                        true,
                        move |next| set_member_relay_enabled(ui, next),
                        p,
                    ),
                    _ => fluent_toggle_switch(
                        Some(SharedString::from("允许本机临时协助转发")),
                        || false,
                        true,
                        true,
                        |_| (),
                        p,
                    ),
                })),
        )
    };

    let netcheck_card = fluent_card(p)
        .child(view().p(px(16.0)).child(netcheck_relay_status_view(state, p)))
        .child(
            fluent_card_header_row()
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    text("实时查看就近中继延迟或执行端到端连接体检。")
                        .text_size(px(12.0))
                        .text_color(p.text_2)
                        .flex_1(),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(action_button_sm(
                            "刷新探测",
                            ButtonVariant::Secondary,
                            p,
                            move || ui.send(Action::RunNetcheck),
                        ))
                        .child(action_button_sm(
                            "连接体检",
                            ButtonVariant::Primary,
                            p,
                            move || ui.open_diag(None),
                        )),
                ),
        );

    let local_network_section = view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(fluent_section_header(
            "本机网络选项",
            "仅对当前设备生效，非创始设备也可独立配置。",
            None,
            p,
        ))
        .child(
            fluent_card_stack()
                .child(local_port_card)
                .child(metered_relay_card)
                .child(member_relay_card)
                .child(netcheck_card),
        );

    // 7. Add/Edit Custom Node ContentDialog
    let custom_node_dialog = when(
        move || node_modal_open.get(),
        move || {
            let is_edit = node_editing_id.with_untracked(Option::is_some);
            let title = if is_edit {
                "编辑自定义服务器"
            } else {
                "添加自定义服务器"
            };

            let probe_status_box = dynamic(move || {
                let probe = state.with(|s| s.custom_node_probe.clone());
                match probe {
                    CustomNodeProbeUiState::Idle => None,
                    CustomNodeProbeUiState::Probing { url } => Some(
                        inline_note(format!("正在探测 {url} 的节点能力…"), Tone::Blue, p)
                            .into_element(),
                    ),
                    CustomNodeProbeUiState::Failed(err) => Some(
                        inline_note(crate::sanitize_diagnostic_text(&err), Tone::Red, p)
                            .into_element(),
                    ),
                    CustomNodeProbeUiState::Ready(res) => {
                        let (auth_lbl, auth_tone) = relay_auth_outcome_view(res.relay_auth);
                        let mut caps_line = view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0));
                        for (cap, cap_lbl) in [
                            (CustomNodeCapability::DataRelay, "数据中继"),
                            (CustomNodeCapability::Signaling, "信令"),
                            (CustomNodeCapability::Observation, "地址观测"),
                        ] {
                            let supported = res.detected_capabilities.contains(&cap);
                            caps_line = caps_line.child(badge(
                                if supported {
                                    format!("✓ {cap_lbl}")
                                } else {
                                    format!("— {cap_lbl}")
                                },
                                if supported {
                                    Tone::Green
                                } else {
                                    Tone::Neutral
                                },
                                p,
                            ));
                        }

                        Some(
                            view()
                                .flex_col()
                                .gap(px(8.0))
                                .p(px(12.0))
                                .rounded(px(4.0))
                                .bg(p.bg_subtle)
                                .border_1()
                                .border_color(p.border)
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(badge(auth_lbl, auth_tone, p))
                                                .child(res.rtt_ms.map(|rtt| {
                                                    badge(format!("{rtt} ms"), Tone::Neutral, p)
                                                })),
                                        )
                                        .child(
                                            text(res.canonical_url.clone())
                                                .font_family("Consolas, monospace")
                                                .text_size(px(11.0))
                                                .text_color(p.text_3),
                                        ),
                                )
                                .child(res.observed_addr.as_deref().map(|addr| {
                                    text(format!("观测外网地址：{addr}"))
                                        .font_family("Consolas, monospace")
                                        .text_size(px(11.5))
                                        .text_color(p.text_2)
                                }))
                                .child(res.detail.as_deref().map(|detail| {
                                    text(crate::sanitize_diagnostic_text(detail))
                                        .text_size(px(11.5))
                                        .text_color(p.text_2)
                                }))
                                .child(caps_line)
                                .into_element(),
                        )
                    }
                }
            });

            let body = view()
                .flex_col()
                .gap(px(12.0))
                .child(
                    text("输入服务器地址（支持自动拆分 ?token=...），探测节点能力后加入对应优先级表。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(4.0))
                        .child(text("服务器地址").text_size(px(12.5)).text_color(p.text_1))
                        .child(
                            style_input(input(), p)
                                .label("服务器地址")
                                .placeholder("https://、mqtts://、ircs:// 或 stun://（可粘贴含 ?token= 地址）")
                                .value(move || node_url_input.get())
                                .on_change(move |value: &str| {
                                    if value.contains('?')
                                        && let Ok((clean_url, Some(extracted))) =
                                            split_url_and_token(value)
                                    {
                                        node_url_input.set(clean_url.clone());
                                        node_token_input.set(extracted);
                                        let (r, s, o) = infer_default_caps(&clean_url);
                                        node_cap_relay.set(r);
                                        node_cap_signal.set(s);
                                        node_cap_obs.set(o);
                                        node_modal_notice.set(Some((
                                            Tone::Blue,
                                            "已自动将 URL 中的 ?token= 拆分至下方访问密钥栏。"
                                                .to_owned(),
                                        )));
                                    } else {
                                        node_url_input.set(value.to_owned());
                                        node_modal_notice.set(None);
                                    }
                                }),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(10.0))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(180.0))
                                .gap(px(4.0))
                                .child(text("访问密钥").text_size(px(12.5)).text_color(p.text_1))
                                .child(
                                    style_input(input(), p)
                                        .label("访问密钥")
                                        .masked(true)
                                        .placeholder(if node_has_existing_token.get_untracked() {
                                            "已配置密钥，留空保持不变"
                                        } else {
                                            "选填（不回显明文）"
                                        })
                                        .value(move || {
                                            node_token_input.with(|v| v.as_str().to_owned())
                                        })
                                        .on_change(move |v: &str| {
                                            node_token_input.set(v.to_owned().into());
                                        }),
                                ),
                        )
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(180.0))
                                .gap(px(4.0))
                                .child(text("显示名称").text_size(px(12.5)).text_color(p.text_1))
                                .child(
                                    style_input(input(), p)
                                        .label("显示名称")
                                        .placeholder("选填，默认使用域名")
                                        .value(move || node_label_input.get())
                                        .on_change(move |v: &str| {
                                            node_label_input.set(v.to_owned());
                                        }),
                                ),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(fluent_cap_toggle_chip(
                                    "数据中继",
                                    move || node_cap_relay.get(),
                                    move || node_cap_relay.set(!node_cap_relay.get_untracked()),
                                    p,
                                ))
                                .child(fluent_cap_toggle_chip(
                                    "信令",
                                    move || node_cap_signal.get(),
                                    move || node_cap_signal.set(!node_cap_signal.get_untracked()),
                                    p,
                                ))
                                .child(fluent_cap_toggle_chip(
                                    "地址观测",
                                    move || node_cap_obs.get(),
                                    move || node_cap_obs.set(!node_cap_obs.get_untracked()),
                                    p,
                                )),
                        )
                        .child(dynamic(move || {
                            let probing = state.with(|s| {
                                matches!(s.custom_node_probe, CustomNodeProbeUiState::Probing { .. })
                            });
                            action_button(
                                if probing {
                                    "正在探测…"
                                } else {
                                    "探测节点能力"
                                },
                                ButtonVariant::Secondary,
                                !probing,
                                move || {
                                    let raw = node_url_input.get_untracked();
                                    match split_url_and_token(&raw) {
                                        Ok((clean_url, url_tok)) => {
                                            if let Some(tok) = url_tok {
                                                node_url_input.set(clean_url.clone());
                                                node_token_input.set(tok);
                                            }
                                            let token_opt = node_token_input.with_untracked(|t| {
                                                let trimmed = t.as_str().trim();
                                                (!trimmed.is_empty()).then(|| trimmed.to_owned())
                                            });
                                            node_modal_notice.set(None);
                                            last_applied_probe.set(None);
                                            ui.send(Action::ProbeCustomNode {
                                                url: clean_url,
                                                auth_token: token_opt,
                                            });
                                        }
                                        Err(err) => {
                                            node_modal_notice.set(Some((Tone::Red, err)));
                                        }
                                    }
                                },
                                p,
                            )
                        })),
                )
                .child(probe_status_box)
                .child(dynamic(move || {
                    node_modal_notice
                        .get()
                        .map(|(tone, msg)| inline_note(msg, tone, p))
                }));

            let footer = view()
                .flex_row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(is_edit.then(|| {
                    action_button_sm("移除服务器", ButtonVariant::Danger, p, move || {
                        if let Some(id) = node_editing_id.get_untracked() {
                            draft.update(|pol| remove_custom_node_from_policy(pol, &id));
                            saved_token_ids.update(|ids| {
                                ids.remove(&id);
                            });
                        }
                        close_node_modal();
                    })
                }))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(action_button_sm("取消", ButtonVariant::Secondary, p, move || {
                            close_node_modal();
                        }))
                        .child(dynamic(move || {
                            let probe = state.with(|s| s.custom_node_probe.clone());
                            let current_url = node_url_input.get();
                            let probed_ok = matches!(
                                &probe,
                                CustomNodeProbeUiState::Ready(res)
                                    if !res.detected_capabilities.is_empty()
                                        && url_eq_canonical(&res.canonical_url, &current_url)
                            );
                            let probe_failed = matches!(
                                &probe,
                                CustomNodeProbeUiState::Failed(_)
                            ) || matches!(
                                &probe,
                                CustomNodeProbeUiState::Ready(res)
                                    if res.detected_capabilities.is_empty()
                            );
                            let primary_label = if is_edit {
                                "保存"
                            } else if probed_ok {
                                "添加"
                            } else if probe_failed {
                                "仍要添加"
                            } else {
                                "探测并添加"
                            };
                            let variant = if probe_failed && !is_edit {
                                ButtonVariant::Secondary
                            } else {
                                ButtonVariant::Primary
                            };
                            action_button_sm(
                                primary_label,
                                variant,
                                p,
                                move || {
                                    let raw_url = node_url_input.get_untracked();
                                    let (clean_url, url_tok) = match split_url_and_token(&raw_url) {
                                        Ok(pair) => pair,
                                        Err(err) => {
                                            node_modal_notice.set(Some((Tone::Red, err)));
                                            return;
                                        }
                                    };
                                    // Decision 2A: require probing newly added URL first; allow
                                    // explicit "仍要添加" override when probe failed/unreachable.
                                    if !is_edit && !probed_ok && !probe_failed {
                                        if let Some(tok) = url_tok {
                                            node_url_input.set(clean_url.clone());
                                            node_token_input.set(tok);
                                        }
                                        let token_opt = node_token_input.with_untracked(|t| {
                                            let trimmed = t.as_str().trim();
                                            (!trimmed.is_empty()).then(|| trimmed.to_owned())
                                        });
                                        node_modal_notice.set(Some((
                                            Tone::Blue,
                                            "正在探测节点能力，探测完成后即可添加（若节点暂未上线可在探测结束后选择「仍要添加」）。"
                                                .to_owned(),
                                        )));
                                        last_applied_probe.set(None);
                                        ui.send(Action::ProbeCustomNode {
                                            url: clean_url,
                                            auth_token: token_opt,
                                        });
                                        return;
                                    }
                                    let mut caps = BTreeSet::new();
                                    if node_cap_relay.get_untracked() {
                                        caps.insert(CustomNodeCapability::DataRelay);
                                    }
                                    if node_cap_signal.get_untracked() {
                                        caps.insert(CustomNodeCapability::Signaling);
                                    }
                                    if node_cap_obs.get_untracked() {
                                        caps.insert(CustomNodeCapability::Observation);
                                    }
                                    if caps.is_empty() {
                                        node_modal_notice.set(Some((
                                            Tone::Red,
                                            "请至少选择一项节点能力（数据中继、信令或地址观测）。"
                                                .to_owned(),
                                        )));
                                        return;
                                    }
                                    let auth_token = url_tok.or_else(|| {
                                        node_token_input.with_untracked(|t| {
                                            let trimmed = t.as_str().trim();
                                            (!trimmed.is_empty())
                                                .then(|| LocalApiSecret::from(trimmed.to_owned()))
                                        })
                                    });
                                    let label = {
                                        let trimmed =
                                            node_label_input.get_untracked().trim().to_owned();
                                        (!trimmed.is_empty()).then_some(trimmed)
                                    };
                                    let editing_id = node_editing_id.get_untracked();
                                    let has_new_token = auth_token.is_some();

                                    let mut saved_id = String::new();
                                    draft.update(|pol| {
                                        if let Some(id) = editing_id.clone() {
                                            saved_id = id.clone();
                                            let old_url = pol
                                                .custom_nodes
                                                .iter()
                                                .find(|n| n.id == id)
                                                .map(|n| n.url.clone());
                                            if let Some(existing) =
                                                pol.custom_nodes.iter_mut().find(|n| n.id == id)
                                            {
                                                existing.url = clean_url.clone();
                                                existing.label = label.clone();
                                                if let Some(tok) = auth_token {
                                                    existing.auth_token = Some(tok);
                                                }
                                                existing.capabilities = caps.clone();
                                            }
                                            sync_custom_node_rules(
                                                pol,
                                                old_url.as_deref(),
                                                &clean_url,
                                                &caps,
                                            );
                                        } else {
                                            let id = next_custom_node_id(&pol.custom_nodes);
                                            saved_id = id.clone();
                                            pol.custom_nodes.push(CustomNodeSpec {
                                                id,
                                                url: clean_url.clone(),
                                                label: label.clone(),
                                                auth_token,
                                                capabilities: caps.clone(),
                                            });
                                        sync_custom_node_rules(pol, None, &clean_url, &caps);
                                    }
                                });
                                    if has_new_token && !saved_id.is_empty() {
                                        saved_token_ids.update(|ids| {
                                            ids.insert(saved_id);
                                        });
                                    }
                                    close_node_modal();
                                },
                            )
                        })),
                );

            fluent_content_dialog(title, move || close_node_modal(), body, footer, p)
        },
    );

    // 8. Preferred Peer Picker ContentDialog
    let preferred_peers_dialog = when(
        move || peers_modal_open.get(),
        move || {
            let body = view()
                .flex_col()
                .gap(px(10.0))
                .child(
                    text("适合有公网 IP 或大带宽的常在线正式成员，开启后会置顶加入「数据中继」优先级表。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                )
                .child(dynamic(move || {
                    let candidates = peer_candidates.get();
                    if candidates.is_empty() {
                        return inline_note(
                            "当前网络暂无其他正式成员设备，添加常在线设备后可指定为优先中继节点。",
                            Tone::Neutral,
                            p,
                        )
                        .into_element();
                    }
                    let selected_peers: Vec<VerifyingKeyId> = draft.with(|pol| {
                        pol.data_relays
                            .iter()
                            .filter_map(|r| match r {
                                DataRelayRule::PreferredPeer { peer, .. } => Some(*peer),
                                _ => None,
                            })
                            .collect()
                    });
                    let mut list = fluent_card_stack();
                    for cand in candidates {
                        let key = cand.key;
                        let is_selected = selected_peers.contains(&key);
                        let a11y = format!("指定 {} 为优先中继节点", cand.name);
                        list = list.child(fluent_card(p).child(
                            fluent_card_header_row()
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(2.0))
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    text(cand.name)
                                                        .text_size(px(13.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(p.text_1),
                                                )
                                                .child(badge(
                                                    if cand.online { "在线" } else { "离线" },
                                                    if cand.online {
                                                        Tone::Green
                                                    } else {
                                                        Tone::Neutral
                                                    },
                                                    p,
                                                )),
                                        )
                                        .child(
                                            text(format!("{} · {}", cand.status_label, cand.short_id))
                                                .text_size(px(12.0))
                                                .text_color(p.text_2),
                                        ),
                                )
                                .child(fluent_toggle_switch(
                                    Some(SharedString::from(a11y)),
                                    move || is_selected,
                                    false,
                                    true,
                                    move |next| {
                                        draft.update(|pol| {
                                            if next {
                                                let exists = pol.data_relays.iter().any(|r| {
                                                    matches!(
                                                        r,
                                                        DataRelayRule::PreferredPeer { peer, .. }
                                                            if *peer == key
                                                    )
                                                });
                                                if !exists {
                                                    pol.data_relays.insert(
                                                        0,
                                                        DataRelayRule::PreferredPeer {
                                                            peer: key,
                                                            enabled: true,
                                                        },
                                                    );
                                                }
                                            } else {
                                                pol.data_relays.retain(|r| {
                                                    !matches!(
                                                        r,
                                                        DataRelayRule::PreferredPeer { peer, .. }
                                                            if *peer == key
                                                    )
                                                });
                                            }
                                        });
                                    },
                                    p,
                                )),
                        ));
                    }
                    list.into_element()
                }));

            let footer = view()
                .flex_row()
                .w_full()
                .justify_end()
                .child(action_button_sm("完成", ButtonVariant::Primary, p, move || {
                    peers_modal_open.set(false);
                }));

            fluent_content_dialog(
                "指定优先中继节点",
                move || peers_modal_open.set(false),
                body,
                footer,
                p,
            )
        },
    );

    let relay_auth_banner = dynamic(move || {
        committed_dto
            .with(|d| d.relay_auth_error.clone())
            .map(|msg| inline_note(msg, Tone::Amber, p))
    });

    view()
        .flex_col()
        .w_full()
        .gap(px(14.0))
        .child(authority_banner)
        .child(relay_auth_banner)
        .child(custom_nodes_section)
        .child(data_relay_section)
        .child(signaling_section)
        .child(observation_section)
        .child(local_network_section)
        .child(custom_node_dialog)
        .child(preferred_peers_dialog)
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 5: LocalServices
// ---------------------------------------------------------------------------

fn local_services_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let services = services_memo(state);
    let peers = peers_memo(state);
    let live = computed(move || state.with(host_ready));

    mount_vn_acl_autoload_effect(ui);
    let expanded_limit_service: Signal<Option<AclService>> = signal(None);

    view()
        .flex_col()
        .w_full()
        .gap(px(16.0))
        .child(
            text(move || match (ui.dev_lens_enabled.get(), ui.mesh_lens_enabled.get()) {
                (true, true) => "日常协作能力请在「本机协作」页直接管理；本页用于管理远程开发白名单与虚拟私网入站规则。",
                (true, false) => "日常协作能力请在「本机协作」页直接管理；本页用于管理远程开发服务的本机白名单放行。",
                (false, true) => "日常协作能力请在「本机协作」页直接管理；本页用于管理本机的虚拟私网入站规则。",
                (false, false) => "日常协作能力请在「本机协作」页直接管理。",
            })
            .text_size(px(13.0))
            .text_color(p.text_2),
        )
        .child(when(
            move || !ui.dev_lens_enabled.get() && !ui.mesh_lens_enabled.get(),
            move || {
                inline_note(
                    "尚未开启「远程开发」或「虚拟私网」模式；可在上一页按需开启。",
                    Tone::Neutral,
                    p,
                )
            },
        ))
        .child(when(
            move || {
                (ui.dev_lens_enabled.get() || ui.mesh_lens_enabled.get())
                    && services.with(Vec::is_empty)
            },
            move || inline_note("正在同步本机服务列表…", Tone::Neutral, p),
        ))
        .child(when(
            move || ui.dev_lens_enabled.get(),
            move || {
                fluent_dev_services_section(ui, services, peers, live, expanded_limit_service, p)
            },
        ))
        .child(when(
            move || ui.mesh_lens_enabled.get(),
            move || fluent_vn_inbound_section(ui, peers, live, p),
        ))
        .into_element()
}

fn fluent_dev_services_section(
    ui: Ui,
    services: Memo<Vec<AclServiceSummary>>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    expanded_limit_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> AnyElement {
    let rows = computed(move || {
        services.with(|all| {
            DEV_SERVICE_ORDER
                .iter()
                .filter_map(|kind| all.iter().find(|entry| entry.service == *kind).cloned())
                .collect::<Vec<_>>()
        })
    });

    when(
        move || !rows.with(Vec::is_empty),
        move || {
            view()
                .flex_col()
                .gap(px(8.0))
                .child(fluent_section_heading("远程开发服务", p))
                .child(fluent_card_stack().child(each(
                    rows,
                    |row| row.service.as_str(),
                    move |row, _| {
                        fluent_service_card(ui, row, peers, live, expanded_limit_service, p)
                    },
                )))
        },
    )
    .into_element()
}

fn fluent_service_card(
    ui: Ui,
    row: ReadSignal<AclServiceSummary>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    expanded_limit_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> AnyElement {
    let service = row.with_untracked(|r| r.service);
    let (icon, name, desc) = local_service_meta(service);
    let can_edit = computed(move || {
        live.get() && row.with(|r| r.supported || service == AclService::Notifications)
    });
    let web_needs_setup =
        computed(move || service == AclService::Web && !row.with(|r| r.enabled));
    let enabled_sig = computed(move || row.with(|r| r.enabled));
    let is_subtractive =
        computed(move || is_daily_service(service) && row.with(|r| r.members_default_allow));
    let denied_peers = computed(move || {
        peers.with(|all| {
            row.with(|r| {
                all.iter()
                    .filter(|peer| r.peer_rules.get(&peer.id) == Some(&false))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });
    let allowed_peers = computed(move || {
        peers.with(|all| {
            row.with(|r| {
                all.iter()
                    .filter(|peer| r.peer_rules.get(&peer.id) != Some(&false))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });
    let is_limit_expanded = computed(move || expanded_limit_service.get() == Some(service));
    let serve_port_count = serve_port_count_memo(ui, service);

    fluent_card(p)
        .child(
            fluent_card_header_row()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(icon, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title(name, p))
                                .child(
                                    text(move || {
                                        if !row.with(|r| r.supported)
                                            && service != AclService::Notifications
                                        {
                                            "当前宿主不支持此服务".to_owned()
                                        } else if web_needs_setup.get() {
                                            "请先在宿主中配置并启动 Web 服务".to_owned()
                                        } else if matches!(
                                            service,
                                            AclService::TcpForward | AclService::UdpForward
                                        ) {
                                            let count = serve_port_count.get();
                                            format!(
                                                "开启后，仅转发你在「远程开发」页白名单开放的端口（当前开放了 {count} 个本地端口）"
                                            )
                                        } else {
                                            desc.to_owned()
                                        }
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    let disabled = !can_edit.get() || web_needs_setup.get();
                    fluent_toggle_switch(
                        Some(SharedString::from(format!("{name}开关"))),
                        move || enabled_sig.get(),
                        disabled,
                        true,
                        move |next| {
                            ui.send(Action::SetLocalServiceEnabled {
                                service,
                                enabled: next,
                            });
                        },
                        p,
                    )
                })),
        )
        .child(when(
            move || enabled_sig.get(),
            move || {
                fluent_expander_body(p)
                    .child(service_acl_body(
                        ui,
                        service,
                        name,
                        row,
                        peers,
                        can_edit,
                        is_subtractive,
                        denied_peers,
                        allowed_peers,
                        is_limit_expanded,
                        expanded_limit_service,
                        true,
                        p,
                    ))
                    .child(serve_ports_manage_subrow(ui, service, serve_port_count, true, p))
            },
        ))
        .into_element()
}

fn fluent_vn_inbound_section(
    ui: Ui,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    let state = ui.state;
    let vn_summary = vn_summary_memo(state);
    let vn_enabled = computed(move || vn_summary.with(|t| t.enabled));
    let can_save_local_acl = computed(move || state.with(|s| s.acl_view().can_save(None).is_ok()));

    let card_vn_switch = fluent_card(p).child(
        fluent_card_header_row()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(14.0))
                    .child(fluent_icon_slot(UiIcon::Server, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(fluent_card_title("虚拟私网总开关与本机 VIP", p))
                            .child(
                                text(move || vn_summary.with(vn_status_description))
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            )
            .child(dynamic(move || {
                let summary = vn_summary.get();
                let disabled = !live.get()
                    || !summary.loaded
                    || !summary.supported
                    || !summary.can_manage_local;
                let enabled = summary.enabled;
                fluent_toggle_switch(
                    Some(SharedString::from("虚拟私网总开关")),
                    move || enabled,
                    disabled,
                    true,
                    move |next| ui.send(Action::SetVirtualNetworkEnabled(next)),
                    p,
                )
            })),
    );

    let card_vip_presets = when(vn_enabled, move || {
        fluent_card(p).child(
            view()
                .flex_col()
                .gap(px(10.0))
                .px(px(16.0))
                .py(px(14.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(fluent_card_title("本机 VIP 快捷入站档位", p))
                        .child(dynamic(move || {
                            let summary = vn_summary.get();
                            if !summary.acl_loaded {
                                badge("同步中", Tone::Neutral, p)
                            } else if summary.vip_rule_count == 0 {
                                badge("严格隔离", Tone::Blue, p)
                            } else {
                                badge(format!("{} 条入站规则", summary.vip_rule_count), Tone::Green, p)
                            }
                        })),
                )
                .child(
                    text(move || vn_summary.with(vn_rules_description))
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                )
                .child(vip_preset_buttons(ui, peers, vn_summary, can_save_local_acl, p)),
        )
    });

    let card_jump_rules = fluent_nav_card(
        UiIcon::Shield,
        "细化私网端口与局域网规则",
        "前往「虚拟私网」管理自定义端口、单设备放行与局域网出口规则",
        || "私网规则抽屉".to_owned(),
        move || ui.jump_to_mesh_rules(None),
        p,
    );

    view()
        .flex_col()
        .gap(px(8.0))
        .child(fluent_section_heading("虚拟私网入站（本机 VIP 与局域网出口）", p))
        .child(
            fluent_card_stack()
                .child(card_vn_switch)
                .child(card_vip_presets)
                .child(card_jump_rules),
        )
        .into_element()
}

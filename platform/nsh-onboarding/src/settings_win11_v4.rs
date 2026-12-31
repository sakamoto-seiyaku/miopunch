//! Windows 11 Fluent 2 full-page Settings (`Route::SettingsPage(page)`):
//! 28px BreadcrumbBar header + unified 980px SettingsCard stack +
//! shared Fluent ToggleSwitch, opaque `ui_kit::fluent_content_dialog` modals,
//! Sticky Commit Bar with `ui.net_policy_dirty` leave guard, terminal environment /
//! WSL & secondary launcher configuration, and complete NetworkAccessPolicy (`接入策略`)
//! editor across all 5 real subpages.

use std::{collections::BTreeSet, rc::Rc};

use miocube_types::{
    NodeId, VerifyingKeyId, host_ipc::LocalApiSecret, network_policy::LocalEgressMode,
};
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{AnyElement, cleanup, dynamic, each, set_clipboard_text, when},
    prelude::*,
};

use crate::{
    Route, SettingsSheetPage, Ui,
    devices_v3::{device_name, host_ready},
    node::{
        AclService, AclServiceSummary, Action, CustomNodeCapability, CustomNodeProbeUiState,
        CustomNodeSpec, DataRelayRule, LocalNetworkPrefs, NetworkAccessPolicy,
        NetworkPolicyValidationError, OFFICIAL_CLOUDFLARE_STUN_URL, OFFICIAL_HTTPS_OBSERVER_URL,
        OFFICIAL_IRC_SIGNALING_URL, OFFICIAL_IROH_RELAY_URL, OFFICIAL_MQTT_SIGNALING_URL,
        ObservationRule, ObservationTransportKind, RelayAuthProbeOutcome, SignalingRule,
        SignalingTransportKind, split_url_and_token,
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
    theme_v4::{
        AccentPreset, AppearanceMode, fluent_card_inset_shadow, fluent_divider_color, tabular_text,
    },
    ui_icons::{FLUENT_ICON_STROKE, UiIcon, icon_view_with_stroke},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs, badge,
        fluent_content_dialog, grouped_node_id, inline_note,
    },
    ui_preferences::DevSecondaryLauncher,
};

/// Render the Windows 11 Fluent 2 full-page Settings route.
pub(crate) fn render_page(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> AnyElement {
    if matches!(
        page,
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag
    ) {
        return render_relay_page_shell(ui, page, p);
    }

    ui.net_policy_dirty.set(false);

    let body = match page {
        SettingsSheetPage::Root => root_page(ui, p),
        SettingsSheetPage::Advanced => advanced_page(ui, p),
        SettingsSheetPage::Backup => backup_page(ui, p),
        SettingsSheetPage::LocalServices => local_services_page(ui, p),
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => unreachable!(),
    };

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
                        .px(px(32.0))
                        .pt(px(24.0))
                        .pb(px(32.0))
                        .flex_col()
                        .gap(px(16.0))
                        .child(fluent_breadcrumb_bar(ui, page, p))
                        .child(body),
                ),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Fluent 2 native primitives
// ---------------------------------------------------------------------------

fn fluent_icon(icon: UiIcon, size_px: f32, stroke: Color) -> CanvasView {
    icon_view_with_stroke(icon, size_px, stroke, FLUENT_ICON_STROKE)
}

fn fluent_breadcrumb_bar(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> View {
    let crumb_link = |label: &'static str, on_press: Rc<dyn Fn()>| {
        button()
            .accessibility_label(Some(SharedString::from(format!("返回 {label}"))))
            .px(px(6.0))
            .py(px(2.0))
            .rounded(px(4.0))
            .bg(Color::TRANSPARENT)
            .hover(move |s| s.bg(p.bg_hover))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
            .on_press(move || on_press())
            .child(
                text(label)
                    .text_size(px(28.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_2),
            )
    };

    let sep = || {
        view()
            .size(px(18.0))
            .items_center()
            .justify_center()
            .child(fluent_icon(UiIcon::ChevronRight, 15.0, p.text_3))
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
        .gap(px(4.0))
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
                    Rc::new(move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Root))),
                ))
                .child(sep())
                .child(crumb_link(
                    "进阶能力与调试",
                    Rc::new(move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced))),
                ))
                .child(sep())
                .child(current("接入策略"));
        }
        SettingsSheetPage::RelayFromDiag => {
            bar = bar
                .child(crumb_link(
                    "连接体检",
                    Rc::new(move || ui.leave_relay_from_diag()),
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
        .pt(px(4.0))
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
    let mut card = view()
        .flex_col()
        .w_full()
        .rounded(px(4.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border);
    if let Some(sheen) = fluent_card_inset_shadow(p) {
        card = card.shadow([sheen]);
    }
    card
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
        .child(fluent_icon(icon, 17.0, p.text_2))
}

fn fluent_expander_toggle_button(
    a11y_label: &'static str,
    expanded: Signal<bool>,
    p: UiPalette,
) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(a11y_label)))
        .size(px(28.0))
        .flex_shrink_0()
        .rounded(px(4.0))
        .bg(Color::TRANSPARENT)
        .hover(move |s| s.bg(p.bg_hover))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .items_center()
        .justify_center()
        .on_press(move || expanded.set(!expanded.get_untracked()))
        .child(dynamic(move || {
            let icon = if expanded.get() {
                UiIcon::ChevronDown
            } else {
                UiIcon::ChevronRight
            };
            fluent_icon(icon, 14.0, p.text_2)
        }))
        .into_element()
}

fn fluent_nav_card(
    icon: UiIcon,
    title: &'static str,
    subtitle: &'static str,
    trailing: impl Fn() -> String + 'static,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let mut card = button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .rounded(px(4.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .hover(move |s| s.bg(p.bg_hover).border_color(p.card_hover_border))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press);
    if let Some(sheen) = fluent_card_inset_shadow(p) {
        card = card.shadow([sheen]);
    }
    card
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
                        .child(tabular_text(trailing).text_size(px(12.5)).text_color(p.text_2))
                        .child(fluent_icon(UiIcon::ChevronRight, 14.0, p.text_3)),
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
        .border_t_color(fluent_divider_color(p))
}

fn fluent_expander_subrow(border_top: bool, p: UiPalette) -> View {
    view()
        .flex_row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .when(border_top, |v| {
            v.pt(px(10.0)).border_t_1().border_t_color(p.border)
        })
}

// ---------------------------------------------------------------------------
// Subpage 1: Root (strictly 6 cohesive Fluent 2 SettingsCards)
// ---------------------------------------------------------------------------

fn root_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let editing_name = ui.settings_editing_name;
    let name_draft = ui.settings_name_draft;
    let appearance_expanded = ui.settings_appearance_expanded;
    let runtime_expanded = ui.settings_runtime_expanded;
    let display_name = display_name_memo(state);
    let has_alias = computed(move || state.with(|s| s.has_device_alias));
    let advanced_summary = advanced_summary_memo(ui);

    // Card 1: 本机名称 (SettingsExpander)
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
                        .rounded(px(4.0))
                        .into_element()
                    } else {
                        action_button_sm("编辑", ButtonVariant::Secondary, p, move || {
                            name_draft.set(display_name.get_untracked());
                            editing_name.set(true);
                        })
                        .rounded(px(4.0))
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
                            .rounded(px(4.0))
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
                                .rounded(px(4.0))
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
                                    .rounded(px(4.0))
                                },
                            ))
                            .child(
                                action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                                    editing_name.set(false);
                                })
                                .rounded(px(4.0)),
                            ),
                    )
            },
        ));

    // Card 2: 外观 (Unified SettingsExpander: mode segmented bar in header; system accent + 6 swatches inside)
    let card_appearance = fluent_appearance_card(ui, appearance_expanded, p);

    // Card 3: 启动与常驻 (Unified SettingsExpander: autostart in header; tray + background sync + quit inside)
    let card_runtime = fluent_runtime_card(ui, runtime_expanded, p);

    // Card 4: 连接体检
    let card_diag = fluent_nav_card(
        UiIcon::Activity,
        "连接体检",
        "检查 P2P 直连、NAT 穿透状态与后台服务健康度",
        || "立即检测".to_owned(),
        move || ui.open_diag(None),
        p,
    );

    // Card 5: 安全、备份与退出网络
    let card_backup = fluent_nav_card(
        UiIcon::Shield,
        "安全、备份与退出网络",
        "加密备份包导出、离线恢复卡校验与退出当前私有网",
        || "备份与恢复".to_owned(),
        move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Backup)),
        p,
    );

    // Card 6: 进阶能力与调试
    let card_advanced = fluent_nav_card(
        UiIcon::Settings,
        "进阶能力与调试",
        "远程开发、虚拟私网、实时诊断条与接入策略选项",
        move || advanced_summary.get(),
        move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced)),
        p,
    );

    fluent_card_stack()
        .child(card_name)
        .child(card_appearance)
        .child(card_runtime)
        .child(card_diag)
        .child(card_backup)
        .child(card_advanced)
        .into_element()
}

fn fluent_appearance_card(ui: Ui, expanded: Signal<bool>, p: UiPalette) -> View {
    let mode_segmented = dynamic(move || {
        let active_mode = ui.theme_config.get().appearance;
        AppearanceMode::ALL.into_iter().fold(
            view()
                .flex_row()
                .items_center()
                .h(px(30.0))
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
                        .px(px(10.0))
                        .h(px(24.0))
                        .rounded(px(3.0))
                        .items_center()
                        .justify_center()
                        .border_1()
                        .bg(if active {
                            crate::theme_v4::fluent_segmented_active_bg(p)
                        } else {
                            Color::TRANSPARENT
                        })
                        .border_color(if active {
                            p.border_strong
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
    });

    fluent_card(p)
        .child(
            fluent_card_header_row()
                .flex_wrap()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(180.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Monitor, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("外观", p))
                                .child(
                                    text(move || appearance_summary(ui.theme_config.get()))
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
                        .child(mode_segmented)
                        .child(fluent_expander_toggle_button(
                            "展开强调色与主题色设置",
                            expanded,
                            p,
                        )),
                ),
        )
        .child(when(
            move || expanded.get(),
            move || {
                fluent_expander_body(p)
                    .child(
                        fluent_expander_subrow(false, p)
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(2.0))
                                    .child(fluent_card_title("跟随 Windows 系统主题色", p))
                                    .child(
                                        text("自动同步系统个性化强调色，点击下方色块可切换为自定义预设。")
                                            .text_size(px(12.0))
                                            .text_color(p.text_2),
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
                    )
                    .child(
                        fluent_expander_subrow(true, p)
                            .flex_wrap()
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(160.0))
                                    .gap(px(2.0))
                                    .child(fluent_card_title("强调色预设", p))
                                    .child(
                                        text(move || {
                                            let cfg = ui.theme_config.get();
                                            if cfg.use_dynamic_system_accent {
                                                "当前已跟随系统主题色".to_owned()
                                            } else {
                                                format!("当前预设：{}", cfg.accent.label())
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
                                        let selected = !cfg.use_dynamic_system_accent
                                            && cfg.accent == preset;
                                        let swatch = theme_accent_swatch(preset);
                                        row.child(
                                            button()
                                                .accessibility_label(Some(SharedString::from(
                                                    preset.label(),
                                                )))
                                                .size(px(24.0))
                                                .rounded(px(4.0))
                                                .bg(swatch)
                                                .items_center()
                                                .justify_center()
                                                .when(selected, |b| {
                                                    b.border_2().border_color(p.text_1)
                                                })
                                                .when(!selected, |b| {
                                                    b.border_1()
                                                        .border_color(p.switch_off_border)
                                                        .hover(move |s| s.border_color(p.text_1))
                                                })
                                                .on_press(move || switch_theme_accent(ui, preset))
                                                .child(selected.then(|| {
                                                    fluent_icon(
                                                        UiIcon::Check,
                                                        13.0,
                                                        crate::theme_v4::swatch_check_color(
                                                            preset.preview_rgb(),
                                                        ),
                                                    )
                                                })),
                                        )
                                    },
                                )
                            })),
                    )
            },
        ))
}

fn fluent_runtime_card(ui: Ui, expanded: Signal<bool>, p: UiPalette) -> View {
    let paused = computed(move || ui.state.with(|s| s.network_paused));

    #[cfg(target_os = "android")]
    let autostart_switch = {
        let boot_enabled = computed(move || {
            ui.state
                .with(|s| matches!(s.auto_start_on_boot, Some(Ok(true))))
        });
        let boot_ready = computed(move || {
            ui.state
                .with(|s| matches!(s.auto_start_on_boot, Some(Ok(_))))
        });
        dynamic(move || {
            fluent_toggle_switch(
                Some(SharedString::from("开机自动启动")),
                move || boot_enabled.get(),
                !boot_ready.get(),
                true,
                move |next| ui.send(Action::SetAutoStartOnBoot(next)),
                p,
            )
        })
        .into_element()
    };

    #[cfg(not(target_os = "android"))]
    let autostart_switch = {
        let autostart_enabled = computed(move || ui.state.with(|s| s.effective_desktop_autostart()));
        fluent_toggle_switch(
            Some(SharedString::from("开机自动启动")),
            move || autostart_enabled.get(),
            false,
            true,
            move |next| ui.send(Action::SetDesktopAutostart(next)),
            p,
        )
    };

    let summary_text = move || {
        let mut parts: Vec<&'static str> = Vec::new();
        #[cfg(not(target_os = "android"))]
        if ui.state.with(|s| s.effective_desktop_autostart()) {
            parts.push("开机自启");
        } else {
            parts.push("手动启动");
        }
        #[cfg(target_os = "android")]
        if ui
            .state
            .with(|s| matches!(s.auto_start_on_boot, Some(Ok(true))))
        {
            parts.push("开机自启");
        } else {
            parts.push("手动启动");
        }
        #[cfg(windows)]
        if ui.close_to_tray.get() {
            parts.push("收入托盘");
        }
        if paused.get() {
            parts.push("联网已暂停");
        } else {
            parts.push("后台在线");
        }
        parts.join(" · ")
    };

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
                        .child(fluent_icon_slot(UiIcon::Power, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(fluent_card_title("开机自启与后台常驻", p))
                                .child(text(summary_text).text_size(px(12.0)).text_color(p.text_2)),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(8.0))
                        .child(autostart_switch)
                        .child(fluent_expander_toggle_button(
                            "展开后台常驻与退出选项",
                            expanded,
                            p,
                        )),
                ),
        )
        .child(when(
            move || expanded.get(),
            move || {
                let mut body = fluent_expander_body(p);

                #[cfg(windows)]
                {
                    body = body.child(
                        fluent_expander_subrow(false, p)
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(2.0))
                                    .child(fluent_card_title("关闭窗口时收入托盘常驻", p))
                                    .child(
                                        text("隐藏到系统托盘并保持在线，不退出应用。")
                                            .text_size(px(12.0))
                                            .text_color(p.text_2),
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
                    );
                }

                let has_tray_above = cfg!(windows);
                body = body.child(
                    fluent_expander_subrow(has_tray_above, p)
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
                                            "联网协作已暂停，保留本机身份与配置，可随时恢复。"
                                        } else {
                                            "保持后台在线并自动同步成员设备协作通道。"
                                        }
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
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
                );

                #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
                {
                    let mode = computed(move || ui.state.with(|s| s.runtime_mode.clone()));
                    body = body.child(dynamic(move || {
                        let blocker = ui.state.with(|s| s.desktop_exit_blocker());
                        let is_service = mode.get().is_service_attached();
                        let (detail, label) = if is_service {
                            (
                                "关闭桌面界面，底层服务继续保持基础连接。",
                                "退出应用",
                            )
                        } else {
                            ("停止本机节点并断开网络连接。", "退出 MioCube")
                        };
                        let btn = if blocker.is_some() {
                            crate::ui_kit::action_button_sm_disabled(
                                label,
                                ButtonVariant::Danger,
                                p,
                            )
                            .rounded(px(4.0))
                        } else {
                            action_button_sm(label, ButtonVariant::Danger, p, move || ui.quit())
                                .rounded(px(4.0))
                        };
                        fluent_expander_subrow(true, p)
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
                    }));
                }

                body
            },
        ))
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
    let local_services_trailing = computed(move || {
        ui.state.with(|s| {
            let prov = s
                .host_features
                .as_ref()
                .and_then(|f| f.terminal_provider.as_ref())
                .or(s.terminal_provider.as_ref());
            if let Some(distro) = prov.and_then(|cfg| cfg.distribution.as_deref()) {
                return format!("WSL · {distro}");
            }
            if let Some(ver) = s
                .terminal_environments
                .as_ref()
                .and_then(|env| env.version.as_deref())
            {
                return ver.to_owned();
            }
            "查看".to_owned()
        })
    });

    view()
        .flex_col()
        .w_full()
        .gap(px(16.0))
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
                                                    text("启用左侧「远程开发」工作区，管理远程终端、端口转发与内网 Web 服务。")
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
                                        .child(fluent_icon_slot(UiIcon::Mesh, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(fluent_card_title("虚拟私网", p))
                                                .child(
                                                    text("启用左侧「虚拟私网」工作区，管理私网设备、子网路由与访问规则。")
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
                                                    text("在窗口底部显示单行连接状态条（直连数、延迟与虚拟私网状态）。")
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
            move || fluent_dev_launchers_section(ui, p),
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
                            "自定义中继、信令与地址观测服务器及本机网络选项",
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
                                    "管理远程终端 WSL 环境、开放端口白名单与私网入站规则",
                                    move || local_services_trailing.get(),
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

fn fluent_dev_launchers_section(ui: Ui, p: UiPalette) -> View {
    let custom_open = signal(matches!(
        ui.dev_secondary_launcher.get_untracked(),
        DevSecondaryLauncher::Custom { .. }
    ));
    let (init_label, init_tpl) = match ui.dev_secondary_launcher.get_untracked() {
        DevSecondaryLauncher::Custom { label, template } => (label, template),
        _ => (String::new(), String::new()),
    };
    let custom_label = signal(init_label);
    let custom_template = signal(init_tpl);
    let custom_err = signal(None::<String>);

    let primary_terminal_card = fluent_card(p).child(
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
                                text("点击远端主机或 tmux 会话时唤起的系统原生终端。")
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
                        row.child(
                            action_button_xs(
                                *label,
                                if active {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || ui.set_preferred_terminal(next_id.clone()),
                            )
                            .rounded(px(4.0)),
                        )
                    },
                )
            })),
    );

    let secondary_launcher_card = fluent_card(p)
        .child(
            fluent_card_header_row()
                .flex_wrap()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(200.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(fluent_icon_slot(UiIcon::Code, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .gap(px(2.0))
                                .child(fluent_card_title("辅助开发工具启动器", p))
                                .child(
                                    text(move || {
                                        let cur = ui.dev_secondary_launcher.get();
                                        format!(
                                            "与「远程开发」顶栏同步 · 当前：{}",
                                            cur.label()
                                        )
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    let cur = ui.dev_secondary_launcher.get();
                    let presets: [(&'static str, DevSecondaryLauncher); 5] = [
                        ("VS Code", DevSecondaryLauncher::VsCode),
                        ("Cursor", DevSecondaryLauncher::Cursor),
                        ("Zed", DevSecondaryLauncher::Zed),
                        ("Windsurf", DevSecondaryLauncher::Windsurf),
                        ("不显示", DevSecondaryLauncher::Hidden),
                    ];
                    let is_custom = matches!(cur, DevSecondaryLauncher::Custom { .. });
                    let mut row = view().flex_row().flex_wrap().gap(px(6.0));
                    for (label, preset) in presets {
                        let active = cur == preset;
                        row = row.child(
                            action_button_xs(
                                label,
                                if active {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || {
                                    custom_open.set(false);
                                    custom_err.set(None);
                                    ui.set_dev_secondary_launcher(preset.clone());
                                },
                            )
                            .rounded(px(4.0)),
                        );
                    }
                    row.child(
                        action_button_xs(
                            "自定义",
                            if is_custom || custom_open.get() {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            },
                            p,
                            move || {
                                let next = !custom_open.get_untracked();
                                if next
                                    && let DevSecondaryLauncher::Custom { label, template } =
                                        ui.dev_secondary_launcher.get_untracked()
                                {
                                    custom_label.set(label);
                                    custom_template.set(template);
                                }
                                custom_err.set(None);
                                custom_open.set(next);
                            },
                        )
                        .rounded(px(4.0)),
                    )
                })),
        )
        .child(when(
            move || custom_open.get(),
            move || {
                fluent_expander_body(p)
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(8.0))
                            .child(
                                view().w(px(180.0)).child(
                                    style_input(input(), p)
                                        .rounded(px(4.0))
                                        .label("显示名称")
                                        .placeholder("如：Fleet")
                                        .value(move || custom_label.get())
                                        .on_change(move |v: &str| {
                                            custom_label.set(v.to_owned());
                                            custom_err.set(None);
                                        }),
                                ),
                            )
                            .child(
                                view().flex_1().min_w(px(240.0)).child(
                                    style_input(input(), p)
                                        .rounded(px(4.0))
                                        .label("命令模板")
                                        .placeholder("支持 {host}、{peer}、{port} 占位符")
                                        .value(move || custom_template.get())
                                        .on_change(move |v: &str| {
                                            custom_template.set(v.to_owned());
                                            custom_err.set(None);
                                        }),
                                ),
                            ),
                    )
                    .child(dynamic(move || {
                        custom_err.get().map(|err| inline_note(err, Tone::Red, p))
                    }))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                                    custom_open.set(false);
                                    custom_err.set(None);
                                })
                                .rounded(px(4.0)),
                            )
                            .child(
                                action_button_sm("保存启动器", ButtonVariant::Primary, p, move || {
                                    let tpl = custom_template.get_untracked().trim().to_owned();
                                    if tpl.is_empty() {
                                        custom_err
                                            .set(Some("请输入自定义启动命令模板。".to_owned()));
                                        return;
                                    }
                                    if let Err(msg) =
                                        crate::terminal_launch::validate_custom_secondary_template(
                                            &tpl,
                                        )
                                    {
                                        custom_err.set(Some(msg.clone()));
                                        ui.show_toast(msg);
                                        return;
                                    }
                                    let lbl = custom_label.get_untracked().trim().to_owned();
                                    ui.set_dev_secondary_launcher(DevSecondaryLauncher::Custom {
                                        label: lbl,
                                        template: tpl,
                                    });
                                    custom_err.set(None);
                                    custom_open.set(false);
                                    ui.show_toast("已更新辅助开发工具启动器".into());
                                })
                                .rounded(px(4.0)),
                            ),
                    )
            },
        ));

    view()
        .flex_col()
        .gap(px(8.0))
        .child(fluent_section_heading("终端与开发启动器", p))
        .child(
            fluent_card_stack()
                .child(primary_terminal_card)
                .child(secondary_launcher_card),
        )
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
    let copied_node_id = signal(false);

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
                    .rounded(px(4.0))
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
                                    text("用于极端故障下找回整个私有网管理权。")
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
                        .rounded(px(4.0))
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
                                    text("离线核对加密恢复文件或纸质恢复卡，不改变当前身份。")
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
                    .rounded(px(4.0))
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

    // Compact local Node ID card (no CLI text wall)
    let card_identity = when(
        move || local_device.with(Option::is_some),
        move || {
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
                                    .child(fluent_card_title("本机节点 ID", p))
                                    .child(dynamic(move || {
                                        local_device.get().map(|d| {
                                            tabular_text(grouped_node_id(&d.id))
                                                .font_family("Consolas, monospace")
                                                .text_size(px(11.5))
                                                .text_color(p.text_2)
                                        })
                                    })),
                            ),
                    )
                    .child(dynamic(move || {
                        let id = local_device
                            .get()
                            .map(|d| d.id)
                            .unwrap_or_default();
                        action_button_sm(
                            if copied_node_id.get() { "已复制" } else { "复制" },
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                if !id.is_empty() {
                                    let _ = set_clipboard_text(id.clone());
                                    copied_node_id.set(true);
                                }
                            },
                        )
                        .rounded(px(4.0))
                    })),
            )
        },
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
                                                        text("终止本机在当前私有网的成员资格并断开跨设备连接。")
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
                                        .rounded(px(4.0))
                                        .disabled(!can_leave.get()),
                                    ),
                            )
                            .child(when(
                                move || !can_leave.get(),
                                move || {
                                    view().px(px(16.0)).pb(px(14.0)).child(inline_note(
                                        "管理员退出需要创世确认，当前设备未持有创世凭证。",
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
                                    "本机是管理员节点，退出将消耗一次创世确认并终止成员资格。已保存的本地文件不受影响。"
                                } else {
                                    "退出后本机将终止当前网络的成员资格并断开连接，本地文件不会被删除。"
                                },
                                Tone::Red,
                                p,
                            ))
                            .child(
                                button_row()
                                    .justify_end()
                                    .child(
                                        action_button_sm(
                                            "取消",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || leave_confirm_open.set(false),
                                        )
                                        .rounded(px(4.0)),
                                    )
                                    .child(
                                        action_button_sm(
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
                                        )
                                        .rounded(px(4.0)),
                                    ),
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
                .child(fluent_section_heading("身份与退出", p))
                .child(fluent_card_stack().child(card_identity).child(card_leave)),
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

fn is_builtin_signaling_url(url: &str) -> bool {
    url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL)
        || url_eq_canonical(url, OFFICIAL_MQTT_SIGNALING_URL)
        || url_eq_canonical(url, OFFICIAL_IRC_SIGNALING_URL)
}

fn is_builtin_observation_url(url: &str) -> bool {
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

fn remove_non_builtin_rules_for_url(policy: &mut NetworkAccessPolicy, target_url: &str) {
    if !url_eq_canonical(target_url, OFFICIAL_IROH_RELAY_URL) {
        policy.data_relays.retain(|rule| {
            !matches!(
                rule,
                DataRelayRule::ExternalRelay { url, .. } if url_eq_canonical(url, target_url)
            )
        });
    }
    if !is_builtin_signaling_url(target_url) {
        policy.signaling.retain(|rule| {
            !rule
                .url
                .as_deref()
                .is_some_and(|url| url_eq_canonical(url, target_url))
        });
    }
    if !is_builtin_observation_url(target_url) {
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
        remove_non_builtin_rules_for_url(policy, prev);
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
    } else if !is_builtin_signaling_url(new_url) {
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
    } else if !is_builtin_observation_url(new_url) {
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
            remove_non_builtin_rules_for_url(policy, &url);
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
            .border_b_color(p.ctrl_border_bottom)
            .items_center()
            .justify_center()
            .when(!disabled, |b| b.hover(move |s| s.bg(p.bg_hover)))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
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

fn probe_result_is_accepted<'a>(
    probe: &'a CustomNodeProbeUiState,
    current_clean_url: &str,
) -> Option<&'a miocube_types::network_policy::CustomNodeProbeResult> {
    let CustomNodeProbeUiState::Ready(res) = probe else {
        return None;
    };
    if res.detected_capabilities.is_empty() {
        return None;
    }
    if matches!(
        res.relay_auth,
        Some(RelayAuthProbeOutcome::AuthDenied | RelayAuthProbeOutcome::Unreachable)
    ) {
        return None;
    }
    if !url_eq_canonical(&res.canonical_url, current_clean_url) {
        return None;
    }
    Some(res)
}

fn readonly_cap_badges(caps: &BTreeSet<CustomNodeCapability>, p: UiPalette) -> View {
    let mut row = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0));
    for (cap, cap_lbl) in [
        (CustomNodeCapability::DataRelay, "数据中继"),
        (CustomNodeCapability::Signaling, "信令"),
        (CustomNodeCapability::Observation, "地址观测"),
    ] {
        let supported = caps.contains(&cap);
        row = row.child(badge(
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
    row
}

fn render_relay_page_shell(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let committed_dto = computed(move || state.with(|s| s.effective_network_policy()));
    let editable_by_local = computed(move || committed_dto.with(|d| d.editable_by_local));
    let draft = signal(state.with_untracked(|s| s.editable_network_policy()));
    let last_synced_dto = signal(state.with_untracked(|s| s.effective_network_policy()));
    let save_guard = signal(crate::PolicySaveGuard::default());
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
    let is_default_policy =
        computed(move || draft.with(|pol| *pol == NetworkAccessPolicy::default_official()));

    effect(move || {
        let dirty = editable_by_local.get() && is_dirty.get();
        ui.net_policy_dirty.set(dirty);
    });
    cleanup(move || ui.net_policy_dirty.set(false));

    effect(move || {
        let next = committed_dto.get();
        if next != last_synced_dto.get_untracked() {
            last_synced_dto.set(next.clone());
            // Sync when clean or right after our explicit save commits (which updates revision/redacts token).
            let mut guard = save_guard.get_untracked();
            let committed = guard.committed(next.revision);
            if committed {
                save_guard.set(guard);
            }
            if committed || !is_dirty.get_untracked() {
                saved_token_ids.set(
                    next.custom_nodes
                        .iter()
                        .filter(|n| n.has_auth_token)
                        .map(|n| n.id.clone())
                        .collect(),
                );
                draft.set(state.with_untracked(|s| s.editable_network_policy()));
                ui.net_policy_dirty.set(false);
            }
        }
    });

    effect(move || {
        let next_err = state.with(|s| {
            s.last_error
                .as_ref()
                .or(s.service_last_error.as_ref())
                .map(|e| format!("{}:{}", e.seq, e.text))
        });
        let mut guard = save_guard.get_untracked();
        if guard.failed(next_err.as_deref()) {
            save_guard.set(guard);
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
    let node_orig_url = signal(String::new());
    let node_orig_caps = signal(BTreeSet::<CustomNodeCapability>::new());
    let node_has_existing_token = signal(false);
    let node_url_input = signal(String::new());
    let node_token_input = signal_with(LocalApiSecret::default(), SignalEquals::Never);
    let node_label_input = signal(String::new());
    let node_modal_notice = signal(None::<(Tone, String)>);

    // Preferred Peer ContentDialog state
    let peers_modal_open = signal(false);

    let close_node_modal = move || {
        node_modal_open.set(false);
        node_editing_id.set(None);
        node_orig_url.set(String::new());
        node_orig_caps.set(BTreeSet::new());
        node_has_existing_token.set(false);
        node_token_input.set(LocalApiSecret::default());
        node_modal_notice.set(None);
        ui.send(Action::ClearCustomNodeProbe);
    };

    let open_add_node_modal = move || {
        node_editing_id.set(None);
        node_orig_url.set(String::new());
        node_orig_caps.set(BTreeSet::new());
        node_has_existing_token.set(false);
        node_url_input.set(String::new());
        node_token_input.set(LocalApiSecret::default());
        node_label_input.set(String::new());
        node_modal_notice.set(None);
        ui.send(Action::ClearCustomNodeProbe);
        node_modal_open.set(true);
    };

    let open_edit_node_modal = move |spec: CustomNodeSpec, has_token: bool| {
        node_editing_id.set(Some(spec.id));
        node_orig_url.set(spec.url.clone());
        node_orig_caps.set(spec.capabilities);
        node_has_existing_token.set(has_token);
        node_url_input.set(spec.url);
        node_token_input.set(LocalApiSecret::default());
        node_label_input.set(spec.label.unwrap_or_default());
        node_modal_notice.set(None);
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

    // 1. Compact status strip (Genesis has no bulky top banner; non-genesis shows concise read-only notice)
    let policy_header_strip = dynamic(move || {
        if editable_by_local.get() {
            let rev = committed_dto.with(|d| d.revision);
            let show_reset = !is_default_policy.get();
            view()
                .flex_row()
                .flex_wrap()
                .w_full()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    tabular_text(if rev > 0 {
                        format!("当前生效版本 v{rev} · 默认优先建立端到端加密直连")
                    } else {
                        "默认接入策略 · 优先建立端到端加密直连".to_owned()
                    })
                    .text_size(px(12.5))
                    .text_color(p.text_2),
                )
                .child(show_reset.then(|| {
                    action_button_xs("恢复默认策略", ButtonVariant::Ghost, p, move || {
                        draft.set(NetworkAccessPolicy::default_official());
                        saved_token_ids.set(BTreeSet::new());
                    })
                    .rounded(px(4.0))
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
                            .gap(px(12.0))
                            .child(fluent_icon_slot(UiIcon::Lock, p))
                            .child(
                                text("仅创始设备可修改团队接入策略；下方「本机网络选项」可独立调整。")
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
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
            "添加自建中继、信令或观测节点，探测通过后自动加入对应优先级表。",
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
                                        tabular_text(if nodes.is_empty() {
                                            "尚未添加自定义服务器，当前使用内置默认通道。".to_owned()
                                        } else {
                                            format!(
                                                "已配置 {} 台自定义服务器（访问密钥已脱敏保存）。",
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
                        .rounded(px(4.0))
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
                            .border_t_color(fluent_divider_color(p))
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
                                    .child(
                                        action_button_xs(
                                            "编辑",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || open_edit_node_modal(edit_spec.clone(), has_token),
                                        )
                                        .rounded(px(4.0)),
                                    )
                                    .child(
                                        action_button_xs(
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
                                        )
                                        .rounded(px(4.0)),
                                    )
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
                .rounded(px(4.0))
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
                        "直连受限时由同网在线正式成员加密转发".to_owned(),
                    ),
                    DataRelayRule::ExternalRelay { url, .. } => {
                        if url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("Iroh 官方节点", Tone::Neutral)),
                                "HTTPS 加密中继 · n0 / Iroh".to_owned(),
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
                                        .gap(px(12.0))
                                        .child((editable && len > 1).then(|| {
                                            fluent_icon(UiIcon::Grip, 14.0, p.text_3)
                                        }))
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

    // 4. Priority Table 2: Signaling (`信令通道`)
    let signaling_section = view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(fluent_section_header(
            "信令通道",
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
                        "经由同网在线正式成员交换打洞信令".to_owned(),
                    ),
                    SignalingTransportKind::IrohRelay => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IROH_RELAY_URL);
                        if url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("Iroh 官方节点", Tone::Neutral)),
                                "HTTPS 加密信令 · n0 / Iroh".to_owned(),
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
                                Some(("EMQX 节点", Tone::Neutral)),
                                "MQTTS 加密信令备用通道 · 第三方服务".to_owned(),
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
                                Some(("Ergo 节点", Tone::Neutral)),
                                "IRCS 加密信令备用通道 · 第三方服务".to_owned(),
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
                                        .gap(px(12.0))
                                        .child((editable && len > 1).then(|| {
                                            fluent_icon(UiIcon::Grip, 14.0, p.text_3)
                                        }))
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
                            .rounded(px(4.0))
                        },
                    ))
            },
        ));

    // 5. Priority Table 3: Observation (`打洞观测`)
    let observation_section = view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(fluent_section_header(
            "打洞观测",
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
                                Some(("默认首选", Tone::Blue)),
                                "HTTPS 加密地址观测 · 检测公网出口".to_owned(),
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
                                Some(("Iroh 官方节点", Tone::Neutral)),
                                "QUIC 地址观测 · n0 / Iroh".to_owned(),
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
                                Some(("Cloudflare STUN", Tone::Neutral)),
                                "STUN 地址观测 · 第三方服务".to_owned(),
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

                let a11y = format!("启用打洞观测 {title}");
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
                                        .gap(px(12.0))
                                        .child((editable && len > 1).then(|| {
                                            fluent_icon(UiIcon::Grip, 14.0, p.text_3)
                                        }))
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
                                    text("有公网 IP 或端口映射时可固定端口；留空或填 0 为自动分配。")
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
                            tabular_text(match cur_port {
                                Some(port) => format!("端口 {port}"),
                                None => "自动分配".to_owned(),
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
                            .rounded(px(4.0))
                        }))
                        .child(
                            action_button_sm(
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
                            )
                            .rounded(px(4.0)),
                        )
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
                                        .rounded(px(4.0))
                                        .label("本机固定监听端口")
                                        .placeholder("1024–65535，留空或填 0 自动分配")
                                        .value(move || port_draft.get())
                                        .on_change(move |v: &str| {
                                            port_draft.set(v.to_owned());
                                            port_error.set(None);
                                        }),
                                ),
                            )
                            .child(
                                action_button_sm("保存端口", ButtonVariant::Primary, p, move || {
                                    let raw = port_draft.get_untracked();
                                    let trimmed = raw.trim();
                                    let parsed = if trimmed.is_empty() || trimmed == "0" {
                                        Ok(None)
                                    } else {
                                        match trimmed.parse::<u16>() {
                                            Ok(port) if port >= 1024 => Ok(Some(port)),
                                            _ => Err(()),
                                        }
                                    };
                                    match parsed {
                                        Ok(listen_port) => {
                                            let mut prefs = state.with_untracked(|s| {
                                                s.effective_local_network_prefs()
                                            });
                                            prefs.listen_port = listen_port;
                                            port_error.set(None);
                                            ui.send(Action::SaveLocalNetworkPrefs(prefs));
                                            editing_port.set(false);
                                        }
                                        Err(()) => {
                                            port_error.set(Some(
                                                "请输入 1024–65535 之间的有效端口号，留空或填 0 表示自动分配。"
                                                    .to_owned(),
                                            ));
                                        }
                                    }
                                })
                                .rounded(px(4.0)),
                            )
                            .child(
                                action_button_sm("取消", ButtonVariant::Secondary, p, move || {
                                    port_error.set(None);
                                    editing_port.set(false);
                                })
                                .rounded(px(4.0)),
                            ),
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
                                text("处于移动热点或按流量计费的网络时，暂停为其他成员转发中继流量。")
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

    let egress_mode_card = fluent_card(p).child(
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
                            .child(fluent_card_title("优先直连物理网卡", p))
                            .child(
                                text("优先经物理网卡直连与探测，绕过系统全局 VPN；关闭后遵循系统隧道。")
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            )
            .child(fluent_toggle_switch(
                Some(SharedString::from("优先直连物理网卡")),
                move || local_prefs.get().egress_mode.prefers_physical_uplink(),
                false,
                true,
                move |next| {
                    let mut prefs: LocalNetworkPrefs =
                        state.with_untracked(|s| s.effective_local_network_prefs());
                    prefs.egress_mode = if next {
                        LocalEgressMode::PhysicalPreferred
                    } else {
                        LocalEgressMode::StrictSystemTunnel
                    };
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
                                            "其他成员直连受限时，允许借道本机转发加密数据。"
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
                .border_t_color(fluent_divider_color(p))
                .child(
                    text("查看就近中继延迟或执行端到端连接体检。")
                        .text_size(px(12.0))
                        .text_color(p.text_2)
                        .flex_1(),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            action_button_sm("刷新探测", ButtonVariant::Secondary, p, move || {
                                ui.send(Action::RunNetcheck);
                            })
                            .rounded(px(4.0)),
                        )
                        .child(
                            action_button_sm("连接体检", ButtonVariant::Primary, p, move || {
                                ui.open_diag(None);
                            })
                            .rounded(px(4.0)),
                        ),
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
                .child(egress_mode_card)
                .child(member_relay_card)
                .child(netcheck_card),
        );

    // 7. Add/Edit Custom Node ContentDialog (100% opaque ui_kit::fluent_content_dialog + strict probe gate)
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
                let raw_url = node_url_input.get();
                let clean_current = split_url_and_token(&raw_url)
                    .map(|(u, _)| u)
                    .unwrap_or_else(|_| raw_url.trim().to_owned());
                let orig_url = node_orig_url.get();
                let token_empty = node_token_input.with(|t| t.as_str().trim().is_empty());
                let orig_caps = node_orig_caps.get();
                let edit_unchanged = is_edit
                    && url_eq_canonical(&clean_current, &orig_url)
                    && token_empty
                    && !orig_caps.is_empty();

                match probe {
                    CustomNodeProbeUiState::Idle => {
                        let caps_preview = if edit_unchanged {
                            readonly_cap_badges(&orig_caps, p)
                        } else {
                            readonly_cap_badges(&BTreeSet::new(), p)
                        };
                        let hint = if edit_unchanged {
                            "未变更地址与密钥，可直接保存名称；如需刷新能力请点击「探测节点能力」。"
                        } else if is_edit {
                            "地址或密钥已变更，请先点击「探测节点能力」，探测通过后方可保存。"
                        } else {
                            "请先点击「探测节点能力」，探测通过后自动识别能力并启用添加。"
                        };
                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .p(px(12.0))
                            .rounded(px(4.0))
                            .bg(p.bg_well)
                            .border_1()
                            .border_color(p.border)
                            .child(caps_preview)
                            .child(text(hint).text_size(px(12.0)).text_color(p.text_2))
                            .into_element()
                    }
                    CustomNodeProbeUiState::Probing { url } => {
                        inline_note(format!("正在探测 {url} 的节点能力…"), Tone::Blue, p)
                            .into_element()
                    }
                    CustomNodeProbeUiState::Failed(err) => {
                        inline_note(crate::sanitize_diagnostic_text(&err), Tone::Red, p)
                            .into_element()
                    }
                    CustomNodeProbeUiState::Ready(res) => {
                        let (auth_lbl, auth_tone) = relay_auth_outcome_view(res.relay_auth);
                        let caps_line = readonly_cap_badges(&res.detected_capabilities, p);
                        let url_stale = !url_eq_canonical(&res.canonical_url, &clean_current);
                        let gate_hint = if url_stale {
                            Some(("地址已修改，请重新探测后再保存。", Tone::Amber))
                        } else if res.relay_auth == Some(RelayAuthProbeOutcome::AuthDenied) {
                            Some(("密钥鉴权未通过，请核对访问密钥后重新探测。", Tone::Red))
                        } else if res.relay_auth == Some(RelayAuthProbeOutcome::Unreachable)
                            || res.detected_capabilities.is_empty()
                        {
                            Some(("未识别到可用能力，请检查地址与端口后重新探测。", Tone::Red))
                        } else {
                            None
                        };

                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .p(px(12.0))
                            .rounded(px(4.0))
                            .bg(p.bg_well)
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
                                                view()
                                                    .self_start()
                                                    .px(px(7.0))
                                                    .py(px(1.0))
                                                    .rounded_full()
                                                    .border_1()
                                                    .border_color(p.border)
                                                    .bg(p.bg_elevated)
                                                    .child(
                                                        tabular_text(format!("{rtt} ms"))
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(p.text_2),
                                                    )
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
                                tabular_text(format!("观测外网地址：{addr}"))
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
                            .child(gate_hint.map(|(msg, tone)| inline_note(msg, tone, p)))
                            .into_element()
                    }
                }
            });

            let body = view()
                .flex_col()
                .gap(px(12.0))
                .child(
                    text("输入服务器地址并探测能力，系统将自动识别中继、信令与观测支持。")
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
                                .rounded(px(4.0))
                                .label("服务器地址")
                                .placeholder("https://relay.example.com（支持 mqtts://、ircs://、stun://）")
                                .value(move || node_url_input.get())
                                .on_change(move |value: &str| {
                                    if value.contains('?')
                                        && let Ok((clean_url, Some(extracted))) =
                                            split_url_and_token(value)
                                    {
                                        node_url_input.set(clean_url);
                                        node_token_input.set(extracted);
                                        node_modal_notice.set(Some((
                                            Tone::Blue,
                                            "已自动将 ?token= 拆分至访问密钥栏。".to_owned(),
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
                                        .rounded(px(4.0))
                                        .label("访问密钥")
                                        .masked(true)
                                        .placeholder(if node_has_existing_token.get_untracked() {
                                            "已保存密钥，留空自动复用"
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
                                        .rounded(px(4.0))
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
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            text("探测节点能力（自动识别）")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(dynamic(move || {
                            let probing = state.with(|s| {
                                matches!(s.custom_node_probe, CustomNodeProbeUiState::Probing { .. })
                            });
                            let has_url = !node_url_input.with(|u| u.trim().is_empty());
                            action_button(
                                if probing {
                                    "正在探测…"
                                } else {
                                    "探测节点能力"
                                },
                                ButtonVariant::Secondary,
                                !probing && has_url,
                                move || {
                                    let raw = node_url_input.get_untracked();
                                    if raw.trim().is_empty() {
                                        node_modal_notice.set(Some((
                                            Tone::Red,
                                            "请先输入服务器地址。".to_owned(),
                                        )));
                                        return;
                                    }
                                    match split_url_and_token(&raw) {
                                        Ok((clean_url, url_tok)) => {
                                            if let Some(tok) = url_tok {
                                                node_url_input.set(clean_url.clone());
                                                node_token_input.set(tok);
                                            }
                                            // Leave auth_token as None when untouched so backend
                                            // `probe_custom_node` reuses the saved server token.
                                            let token_opt = node_token_input.with_untracked(|t| {
                                                let trimmed = t.as_str().trim();
                                                (!trimmed.is_empty()).then(|| trimmed.to_owned())
                                            });
                                            node_modal_notice.set(None);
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
                            .rounded(px(4.0))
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
                    .rounded(px(4.0))
                }))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            action_button_sm("取消", ButtonVariant::Secondary, p, move || {
                                close_node_modal();
                            })
                            .rounded(px(4.0)),
                        )
                        .child(dynamic(move || {
                            let probe = state.with(|s| s.custom_node_probe.clone());
                            let raw_url = node_url_input.get();
                            let clean_current = split_url_and_token(&raw_url)
                                .map(|(u, _)| u)
                                .unwrap_or_else(|_| raw_url.trim().to_owned());
                            let accepted_probe =
                                probe_result_is_accepted(&probe, &clean_current).cloned();
                            let edit_unchanged = is_edit
                                && url_eq_canonical(&clean_current, &node_orig_url.get())
                                && node_token_input.with(|t| t.as_str().trim().is_empty())
                                && !node_orig_caps.with(BTreeSet::is_empty);
                            let can_submit = accepted_probe.is_some() || edit_unchanged;
                            let primary_label = if is_edit { "保存服务器" } else { "添加服务器" };

                            action_button(
                                primary_label,
                                ButtonVariant::Primary,
                                can_submit,
                                move || {
                                    let raw_url = node_url_input.get_untracked();
                                    let (clean_url, url_tok) = match split_url_and_token(&raw_url) {
                                        Ok(pair) => pair,
                                        Err(err) => {
                                            node_modal_notice.set(Some((Tone::Red, err)));
                                            return;
                                        }
                                    };
                                    let caps = if let Some(res) = accepted_probe.as_ref() {
                                        res.detected_capabilities.clone()
                                    } else if edit_unchanged {
                                        node_orig_caps.get_untracked()
                                    } else {
                                        node_modal_notice.set(Some((
                                            Tone::Red,
                                            "请先探测节点能力并通过验证。".to_owned(),
                                        )));
                                        return;
                                    };
                                    if caps.is_empty() {
                                        node_modal_notice.set(Some((
                                            Tone::Red,
                                            "探测结果未包含可用节点能力。".to_owned(),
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
                                    let duplicate_url = draft.with_untracked(|pol| {
                                        pol.custom_nodes.iter().any(|n| {
                                            editing_id.as_deref() != Some(n.id.as_str())
                                                && url_eq_canonical(&n.url, &clean_url)
                                        })
                                    });
                                    if duplicate_url {
                                        node_modal_notice.set(Some((
                                            Tone::Red,
                                            "该服务器地址已存在，请勿重复添加。".to_owned(),
                                        )));
                                        return;
                                    }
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
                                                // Preserve saved server token when user leaves input blank.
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
                                p,
                            )
                            .rounded(px(4.0))
                        })),
                );

            fluent_content_dialog(
                &p,
                title,
                body.into_element(),
                footer.into_element(),
                close_node_modal,
            )
        },
    );

    // 8. Preferred Peer Picker ContentDialog (100% opaque ui_kit::fluent_content_dialog)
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
                        list = list.child(
                            view()
                                .flex_col()
                                .w_full()
                                .rounded(px(4.0))
                                .bg(p.bg_well)
                                .border_1()
                                .border_color(p.border)
                                .child(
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
                .child(
                    action_button_sm("完成", ButtonVariant::Primary, p, move || {
                        peers_modal_open.set(false);
                    })
                    .rounded(px(4.0)),
                );

            fluent_content_dialog(
                &p,
                "指定优先中继节点",
                body.into_element(),
                footer.into_element(),
                move || peers_modal_open.set(false),
            )
        },
    );

    let relay_auth_banner = dynamic(move || {
        committed_dto
            .with(|d| d.relay_auth_error.clone())
            .map(|msg| inline_note(msg, Tone::Amber, p))
    });

    // Bottom Sticky Commit Bar (only shown on genesis device when draft is dirty or invalid)
    let sticky_commit_bar = when(
        move || editable_by_local.get() && (is_dirty.get() || validation.get().is_err()),
        move || {
            view()
                .flex_shrink_0()
                .w_full()
                .items_center()
                .bg(p.bg_elevated)
                .border_t_1()
                .border_t_color(p.border_strong)
                .child(
                    view()
                        .w_full()
                        .max_w(px(980.0))
                        .px(px(32.0))
                        .py(px(12.0))
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(dynamic(move || match validation.get() {
                            Ok(()) => view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(view().size(px(8.0)).rounded_full().bg(p.amber))
                                .child(
                                    text("接入策略有未保存更改，保存后将同步至全网成员。")
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .into_element(),
                            Err(err) => view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(view().size(px(8.0)).rounded_full().bg(p.red))
                                .child(
                                    text(policy_validation_message(err))
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.red_ink),
                                )
                                .into_element(),
                        }))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    action_button_sm(
                                        "放弃修改",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            save_guard.set(crate::PolicySaveGuard::default());
                                            let base = state.with_untracked(|s| {
                                                let dto = s.effective_network_policy();
                                                saved_token_ids.set(
                                                    dto.custom_nodes
                                                        .iter()
                                                        .filter(|n| n.has_auth_token)
                                                        .map(|n| n.id.clone())
                                                        .collect(),
                                                );
                                                s.editable_network_policy()
                                            });
                                            draft.set(base);
                                            ui.net_policy_dirty.set(false);
                                        },
                                    )
                                    .rounded(px(4.0)),
                                )
                                .child(dynamic(move || {
                                    let saving = save_guard.with(|g| g.in_flight);
                                    let can_save = !saving && validation.get().is_ok();
                                    action_button(
                                        if saving { "正在保存…" } else { "保存并生效" },
                                        ButtonVariant::Primary,
                                        can_save,
                                        move || {
                                            let current = draft.get_untracked();
                                            if current.validate().is_ok() {
                                                let committed_rev =
                                                    committed_dto.with_untracked(|d| d.revision);
                                                let current_err = state.with_untracked(|s| {
                                                    s.last_error
                                                        .as_ref()
                                                        .or(s.service_last_error.as_ref())
                                                        .map(|e| format!("{}:{}", e.seq, e.text))
                                                });
                                                save_guard
                                                    .update(|g| g.begin(committed_rev, current_err));
                                                ui.send(Action::SaveNetworkPolicy {
                                                    policy: current,
                                                    confirmation: None,
                                                });
                                            }
                                        },
                                        p,
                                    )
                                    .rounded(px(4.0))
                                })),
                        ),
                )
        },
    );

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .bg(Color::TRANSPARENT)
        .child(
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
                                .px(px(32.0))
                                .pt(px(24.0))
                                .pb(px(32.0))
                                .flex_col()
                                .gap(px(14.0))
                                .child(fluent_breadcrumb_bar(ui, page, p))
                                .child(policy_header_strip)
                                .child(relay_auth_banner)
                                .child(custom_nodes_section)
                                .child(data_relay_section)
                                .child(signaling_section)
                                .child(observation_section)
                                .child(local_network_section),
                        ),
                ),
        )
        .child(sticky_commit_bar)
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
                (true, true) => "日常协作请在「本机协作」页管理；本页管理远程开发白名单、终端环境与虚拟私网入站规则。",
                (true, false) => "日常协作请在「本机协作」页管理；本页管理远程开发服务的本机白名单与终端环境。",
                (false, true) => "日常协作请在「本机协作」页管理；本页管理本机的虚拟私网入站规则。",
                (false, false) => "日常协作请在「本机协作」页管理。",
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

fn fluent_terminal_env_card(ui: Ui, p: UiPalette) -> View {
    let state = ui.state;
    let auto_loaded = signal(false);

    effect(move || {
        if !auto_loaded.get_untracked()
            && state.with(|s| s.terminal_environments.is_none() && host_ready(s))
        {
            auto_loaded.set(true);
            ui.send(Action::LoadTerminalEnvironments);
        }
    });

    let env_memo = computed(move || state.with(|s| s.terminal_environments.clone()));
    let provider_memo = computed(move || {
        state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.terminal_provider.clone())
                .or_else(|| s.terminal_provider.clone())
        })
    });

    fluent_card(p)
        .child(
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
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(fluent_card_title("远程终端环境", p))
                                        .child(dynamic(move || {
                                            match env_memo.get() {
                                                Some(env) if env.tmux_available => Some(badge(
                                                    env.version
                                                        .unwrap_or_else(|| "tmux 就绪".to_owned()),
                                                    Tone::Green,
                                                    p,
                                                )),
                                                Some(_) => {
                                                    Some(badge("未检测到 tmux", Tone::Amber, p))
                                                }
                                                None => None,
                                            }
                                        })),
                                )
                                .child(
                                    text("默认复用用户系统 tmux，无需配置私有目录。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(
                    action_button_sm("探测环境", ButtonVariant::Secondary, p, move || {
                        ui.send(Action::LoadTerminalEnvironments);
                    })
                    .rounded(px(4.0)),
                ),
        )
        .child(dynamic(move || {
            let env = env_memo.get()?;
            let prov = provider_memo.get();
            let current_distro = prov.as_ref().and_then(|cfg| cfg.distribution.clone());
            let current_enabled = prov.as_ref().map_or(true, |cfg| cfg.enabled);
            let is_windows_wsl =
                env.platform.eq_ignore_ascii_case("windows") || !env.distributions.is_empty();

            let mut body = fluent_expander_body(p);

            if is_windows_wsl {
                if !env.active_user_session {
                    body = body.child(inline_note(
                        "当前无活跃 Windows 登录用户会话，服务模式暂无法访问用户 WSL。",
                        Tone::Amber,
                        p,
                    ));
                }
                if env.distributions.is_empty() {
                    body = body.child(
                        text("未检测到已安装的 WSL 发行版，请先安装 WSL 并在其中安装 tmux。")
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    );
                } else {
                    let mut chips = view().flex_row().flex_wrap().items_center().gap(px(6.0));
                    let is_auto = current_distro.is_none();
                    chips = chips.child(
                        action_button_xs(
                            "默认 WSL",
                            if is_auto {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            },
                            p,
                            move || {
                                ui.send(Action::ConfigureTerminalProvider {
                                    directory: String::new(),
                                    distribution: None,
                                    enabled: current_enabled,
                                });
                            },
                        )
                        .rounded(px(4.0)),
                    );
                    for distro in env.distributions {
                        let active = current_distro.as_deref() == Some(distro.as_str());
                        let next_distro = distro.clone();
                        chips = chips.child(
                            action_button_xs(
                                distro,
                                if active {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || {
                                    ui.send(Action::ConfigureTerminalProvider {
                                        directory: String::new(),
                                        distribution: Some(next_distro.clone()),
                                        enabled: current_enabled,
                                    });
                                },
                            )
                            .rounded(px(4.0)),
                        );
                    }
                    body = body.child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                text("默认 WSL 发行版")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(chips),
                    );
                }
            } else if env.tmux_available {
                body = body.child(
                    text("已检测到用户系统 tmux，远程终端会话将直接复用当前用户配置与默认 shell。")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                );
            } else {
                body = body.child(
                    text("未检测到可用的 tmux，请先安装 tmux 后点击「探测环境」。")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                );
            }

            Some(body)
        }))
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

    view()
        .flex_col()
        .gap(px(8.0))
        .child(fluent_section_heading("远程开发服务与终端环境", p))
        .child(
            fluent_card_stack()
                .child(fluent_terminal_env_card(ui, p))
                .child(each(
                    rows,
                    |row| row.service.as_str(),
                    move |row, _| {
                        fluent_service_card(ui, row, peers, live, expanded_limit_service, p)
                    },
                )),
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
                                    tabular_text(move || {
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
                                                "仅转发「远程开发」白名单开放的端口（当前开放 {count} 个）"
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
                    .child(fluent_icon_slot(UiIcon::Mesh, p))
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
                                view()
                                    .self_start()
                                    .px(px(7.0))
                                    .py(px(1.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(p.green_border)
                                    .bg(p.green_soft)
                                    .child(
                                        tabular_text(format!("{} 条入站规则", summary.vip_rule_count))
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.green),
                                    )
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

//! Windows 11 Fluent 2 full-page Settings (`Route::SettingsPage(page)`):
//! BreadcrumbBar header + 820px max-width SettingsCard stack (8px radius, 4px gap) +
//! Fluent ToggleSwitch with leading `开`/`关` labels across all 5 real subpages.

use std::rc::Rc;

use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, each, when},
    prelude::*,
};

use crate::{
    Route, SettingsSheetPage, Ui,
    devices_v3::host_ready,
    node::{AclService, AclServiceSummary, Action},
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
    terminal_launch::TERMINAL_APP_OPTIONS,
    theme_v4::{AccentPreset, AppearanceMode},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs, badge,
        grouped_node_id, inline_note,
    },
};

/// Render the Windows 11 Fluent 2 full-page Settings route.
pub(crate) fn render_page(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> AnyElement {
    let body = match page {
        SettingsSheetPage::Root => root_page(ui, p),
        SettingsSheetPage::Advanced => advanced_page(ui, p),
        SettingsSheetPage::Backup => backup_page(ui, p),
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => relay_page(ui, p),
        SettingsSheetPage::LocalServices => local_services_page(ui, p),
    };

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .bg(p.bg_canvas)
        .child(
            view()
                .w_full()
                .items_center()
                .child(
                    view()
                        .w_full()
                        .max_w(px(820.0))
                        .px(px(28.0))
                        .py(px(22.0))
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

fn fluent_breadcrumb_bar(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> View {
    let crumb_link = |label: &'static str, on_press: Rc<dyn Fn()>| {
        button()
            .accessibility_label(Some(SharedString::from(format!("返回 {label}"))))
            .px(px(6.0))
            .py(px(3.0))
            .rounded(px(6.0))
            .bg(Color::TRANSPARENT)
            .hover(|s| s.bg(p.bg_hover))
            .on_press(move || on_press())
            .child(
                text(label)
                    .text_size(px(20.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_2),
            )
    };

    let sep = || {
        text("›")
            .text_size(px(20.0))
            .font_weight(FontWeight::NORMAL)
            .text_color(p.text_3)
    };

    let current = |label: &'static str| {
        text(label)
            .text_size(px(24.0))
            .font_weight(FontWeight::BOLD)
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
        SettingsSheetPage::LocalServices | SettingsSheetPage::Relay => {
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
        SettingsSheetPage::RelayFromDiag => {
            bar = bar
                .child(crumb_link(
                    "连接体检",
                    Rc::new(move || {
                        ui.navigate(Route::SettingsPage(SettingsSheetPage::Root));
                        ui.open_diag(None);
                    }),
                ))
                .child(sep())
                .child(current("网络中继"));
        }
    }
    bar
}

fn fluent_section_heading(title: &'static str, p: UiPalette) -> Text {
    text(title)
        .text_size(px(13.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_1)
}

fn fluent_card_stack() -> View {
    view().flex_col().w_full().gap(px(4.0))
}

fn fluent_card(p: UiPalette) -> View {
    view()
        .flex_col()
        .w_full()
        .rounded(px(8.0))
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
        .py(px(13.0))
}

fn fluent_card_title(label: &'static str, p: UiPalette) -> Text {
    text(label)
        .text_size(px(14.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.text_1)
}

fn fluent_icon_slot(icon: UiIcon, p: UiPalette) -> View {
    view()
        .size(px(22.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .child(icon_view(icon, 18.0, p.text_2))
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
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .hover(|s| s.bg(p.bg_hover).border_color(p.card_hover_border))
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

/// Windows 11 Fluent 2 ToggleSwitch with leading `开` / `关` state label.
fn fluent_toggle_switch(
    label: Option<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    let checked = Rc::new(checked);
    let c_text = checked.clone();
    let c_bg = checked.clone();
    let c_border = checked.clone();
    let c_knob = checked.clone();
    let c_knob_bg = checked.clone();
    let c_press = checked.clone();

    let mut btn = button()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(10.0))
        .px(px(4.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(Color::TRANSPARENT)
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.45))
        .on_press(move || {
            if !disabled {
                on_toggle(!c_press());
            }
        });
    if let Some(a11y) = label {
        btn = btn.accessibility_label(Some(a11y));
    }

    btn.child(
        text(move || if c_text() { "开" } else { "关" })
            .text_size(px(13.0))
            .font_weight(FontWeight::NORMAL)
            .text_color(p.text_2),
    )
    .child(
        view()
            .w(px(40.0))
            .h(px(20.0))
            .px(px(3.0))
            .rounded_full()
            .flex_row()
            .items_center()
            .border_1()
            .bg(move || {
                if c_bg() {
                    p.accent
                } else {
                    Color::TRANSPARENT
                }
            })
            .border_color(move || if c_border() { p.accent } else { p.border_strong })
            .child(
                view()
                    .size(px(12.0))
                    .rounded_full()
                    .bg(move || if c_knob_bg() { p.on_accent } else { p.text_2 })
                    .ml(move || px(if c_knob() { 20.0 } else { 0.0 })),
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
    let card_tray = fluent_tray_or_boot_card(ui, p);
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
        "开启远程开发、虚拟私网、实时诊断条与网络中继选项",
        move || advanced_summary.get(),
        move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced)),
        p,
    );

    let card_quit = fluent_desktop_quit_card(ui, p);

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
                .child(
                    fluent_card_stack()
                        .child(card_tray)
                        .child(card_sync)
                        .child(card_diag),
                ),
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
                        .gap(px(4.0))
                        .p(px(3.0))
                        .rounded(px(8.0))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border),
                    |bar, mode| {
                        let active = active_mode == mode;
                        bar.child(
                            button()
                                .accessibility_label(Some(SharedString::from(mode.label())))
                                .px(px(12.0))
                                .h(px(28.0))
                                .rounded(px(6.0))
                                .items_center()
                                .justify_center()
                                .bg(if active { p.accent } else { Color::TRANSPARENT })
                                .when(!active, |b| b.hover(|s| s.bg(p.bg_hover)))
                                .on_press(move || switch_theme_appearance(ui, mode))
                                .child(
                                    text(mode.label())
                                        .text_size(px(12.5))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if active { p.on_accent } else { p.text_1 }),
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
                                    .size(px(32.0))
                                    .rounded(px(6.0))
                                    .bg(swatch)
                                    .items_center()
                                    .justify_center()
                                    .when(selected, |b| b.border_2().border_color(p.text_1))
                                    .when(!selected, |b| {
                                        b.border_1()
                                            .border_color(p.border)
                                            .hover(|s| s.border_color(p.text_2))
                                    })
                                    .on_press(move || switch_theme_accent(ui, preset))
                                    .child(selected.then(|| {
                                        text("✓")
                                            .text_size(px(15.0))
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

fn fluent_tray_or_boot_card(ui: Ui, p: UiPalette) -> View {
    #[cfg(windows)]
    {
        let is_service = computed(move || ui.state.with(|s| s.runtime_mode.is_service_attached()));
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
                                .child(fluent_card_title("关闭窗口时收入托盘常驻", p))
                                .child(
                                    text(move || {
                                        if is_service.get() {
                                            "关闭主窗口时隐藏到系统托盘；后台系统服务已随开机自动运行。"
                                        } else {
                                            "关闭主窗口时隐藏到系统托盘并保持在线，不退出应用。"
                                        }
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(fluent_toggle_switch(
                    Some(SharedString::from("关闭窗口时收入托盘常驻")),
                    move || ui.close_to_tray.get(),
                    false,
                    move |next| ui.set_close_to_tray(next),
                    p,
                )),
        )
    }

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
                        move |next| ui.send(Action::SetAutoStartOnBoot(next)),
                        p,
                    )
                })),
        )
    }

    #[cfg(not(any(windows, target_os = "android")))]
    {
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
                                .child(fluent_card_title("关闭窗口时收入托盘常驻", p))
                                .child(
                                    text("仅桌面托盘宿主支持收入系统托盘。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(fluent_toggle_switch(
                    Some(SharedString::from("关闭窗口时收入托盘常驻")),
                    move || ui.close_to_tray.get(),
                    true,
                    move |_| (),
                    p,
                )),
        )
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
                            "网络中继",
                            "直连受限时自动回落中继与成员协助转发",
                            move || relay_summary.get(),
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
// Subpage 4: Relay / RelayFromDiag
// ---------------------------------------------------------------------------

fn relay_page(ui: Ui, p: UiPalette) -> AnyElement {
    let netcheck_card = fluent_card(p)
        .child(view().p(px(16.0)).child(netcheck_relay_status_view(ui.state, p)))
        .child(
            fluent_card_header_row()
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    text("默认自动就近选择官方中继节点，无需手动配置。")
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
                        move |next| set_member_relay_enabled(ui, next),
                        p,
                    ),
                    _ => fluent_toggle_switch(
                        Some(SharedString::from("允许本机临时协助转发")),
                        || false,
                        true,
                        |_| (),
                        p,
                    ),
                })),
        )
    };

    view()
        .flex_col()
        .w_full()
        .gap(px(14.0))
        .child(inline_note(
            "MioCube 始终优先建立局域网或公网 P2P 直连；仅当双方 NAT 严格受限时自动回落中继。所有数据全程端到端加密，中继节点无法解密任何内容。",
            Tone::Blue,
            p,
        ))
        .child(fluent_card_stack().child(netcheck_card).child(member_relay_card))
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

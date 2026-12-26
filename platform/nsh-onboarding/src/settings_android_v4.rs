//! Android 16 Material 3 Expressive full-page Settings Tab (`Route::SettingsPage(page)`):
//! M3 TopAppBar (22px root title; 48x48 `←` touch circle on subpages),
//! 2dp-gapped Expressive segmented rounded card groups (24px outer / 6px inner radii, zero `›`),
//! M3 52x32 switches with `✓`, morphing pill theme mode selector, Material You dynamic color
//! toggle, and two-tone split color discs across all 5 real subpages.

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
        theme_accent_secondary_swatch, theme_accent_swatch, toggle_dynamic_accent,
        verification_result_view, vip_preset_buttons, vn_rules_description, vn_status_description,
        vn_summary_memo,
    },
    terminal_launch::TERMINAL_APP_OPTIONS,
    theme_v4::{AccentPreset, AppearanceMode},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, badge, grouped_node_id,
        inline_note,
    },
};

/// Render the Android 16 Material 3 Expressive full-page Settings route.
pub(crate) fn render_page(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> AnyElement {
    let body = match page {
        SettingsSheetPage::Root => root_page(ui, p),
        SettingsSheetPage::Advanced => advanced_page(ui, p),
        SettingsSheetPage::Backup => backup_page(ui, p),
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => relay_page(ui, p),
        SettingsSheetPage::LocalServices => local_services_page(ui, p),
    };

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .bg(p.bg_canvas)
        .child(m3_top_app_bar(ui, page, p))
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.0))
                .w_full()
                .child(
                    view()
                        .w_full()
                        .items_center()
                        .child(
                            view()
                                .w_full()
                                .max_w(px(640.0))
                                .px(px(16.0))
                                .pt(px(4.0))
                                .pb(px(28.0))
                                .flex_col()
                                .gap(px(16.0))
                                .child(body),
                        ),
                ),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Material 3 Expressive primitives (zero iOS chevrons, zero `‹` back labels)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpressivePos {
    Only,
    First,
    Middle,
    Last,
}

fn expressive_pos_for(index: usize, len: usize) -> ExpressivePos {
    if len <= 1 {
        ExpressivePos::Only
    } else if index == 0 {
        ExpressivePos::First
    } else if index + 1 >= len {
        ExpressivePos::Last
    } else {
        ExpressivePos::Middle
    }
}

fn m3_top_app_bar(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> View {
    let title = page_title(page);
    if page == SettingsSheetPage::Root {
        return view()
            .flex_shrink_0()
            .w_full()
            .min_h(px(64.0))
            .px(px(20.0))
            .py(px(14.0))
            .bg(p.bg_canvas)
            .flex_row()
            .items_center()
            .child(
                text(title)
                    .text_size(px(22.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_1),
            );
    }

    let on_back: Rc<dyn Fn()> = match page {
        SettingsSheetPage::LocalServices | SettingsSheetPage::Relay => {
            Rc::new(move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced)))
        }
        SettingsSheetPage::RelayFromDiag => Rc::new(move || {
            ui.navigate(Route::SettingsPage(SettingsSheetPage::Root));
            ui.open_diag(None);
        }),
        SettingsSheetPage::Backup | SettingsSheetPage::Advanced | SettingsSheetPage::Root => {
            Rc::new(move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Root)))
        }
    };

    view()
        .flex_shrink_0()
        .w_full()
        .min_h(px(64.0))
        .px(px(8.0))
        .py(px(8.0))
        .bg(p.bg_canvas)
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("返回")))
                .size(px(48.0))
                .rounded_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_hover))
                .active(|s| s.bg(p.bg_subtle))
                .items_center()
                .justify_center()
                .on_press(move || on_back())
                .child(
                    text("←")
                        .text_size(px(21.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                ),
        )
        .child(
            text(title)
                .text_size(px(20.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_1),
        )
}

fn m3_section_label(label: &'static str, p: UiPalette) -> View {
    view().px(px(12.0)).pb(px(4.0)).child(
        text(label)
            .text_size(px(13.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.accent),
    )
}

fn m3_group() -> View {
    view().flex_col().w_full().gap(px(2.0))
}

fn apply_expressive_radii(v: View, pos: ExpressivePos) -> View {
    match pos {
        ExpressivePos::Only => v.rounded(px(24.0)),
        ExpressivePos::First => v.rounded_t(px(24.0)).rounded_b(px(6.0)),
        ExpressivePos::Middle => v.rounded(px(6.0)),
        ExpressivePos::Last => v.rounded_t(px(6.0)).rounded_b(px(24.0)),
    }
}

fn m3_card(pos: ExpressivePos, p: UiPalette) -> View {
    apply_expressive_radii(
        view().flex_col().w_full().bg(p.bg_card).overflow_hidden(),
        pos,
    )
}

fn m3_row_shell() -> View {
    view()
        .flex_row()
        .w_full()
        .min_h(px(64.0))
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .px(px(16.0))
        .py(px(13.0))
}

fn m3_icon_badge(icon: UiIcon, p: UiPalette) -> View {
    view()
        .size(px(40.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(p.accent_soft)
        .items_center()
        .justify_center()
        .child(icon_view(icon, 19.0, p.accent))
}

fn m3_item_title(label: &'static str, p: UiPalette) -> Text {
    text(label)
        .text_size(px(15.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.text_1)
}

fn m3_nav_item(
    pos: ExpressivePos,
    icon: UiIcon,
    title: &'static str,
    subtitle: &'static str,
    trailing: Option<Rc<dyn Fn() -> String>>,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let inner = button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .on_press(on_press)
        .child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(icon, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title(title, p))
                                .child(
                                    text(subtitle)
                                        .text_size(px(12.5))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(trailing.map(|pill_fn| {
                    view()
                        .flex_shrink_0()
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .child(
                            text(move || pill_fn())
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        )
                })),
        );

    m3_card(pos, p).child(inner).into_element()
}

/// Material 3 wide-track 52x32 switch with a 24px `✓` thumb when ON and 16px thumb when OFF.
fn m3_switch(
    label: Option<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    let checked = Rc::new(checked);
    let c_track_bg = checked.clone();
    let c_track_border = checked.clone();
    let c_thumb = checked.clone();
    let c_press = checked.clone();

    let mut btn = button()
        .flex_shrink_0()
        .w(px(52.0))
        .h(px(32.0))
        .rounded_full()
        .flex_row()
        .items_center()
        .border_2()
        .bg(move || {
            if c_track_bg() {
                p.accent
            } else {
                p.bg_subtle
            }
        })
        .border_color(move || {
            if c_track_border() {
                p.accent
            } else {
                p.border_strong
            }
        })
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

    btn.child(dynamic(move || {
        if c_thumb() {
            view()
                .ml(px(22.0))
                .size(px(24.0))
                .rounded_full()
                .bg(p.on_accent)
                .items_center()
                .justify_center()
                .child(
                    text("✓")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.accent),
                )
                .into_element()
        } else {
            view()
                .ml(px(6.0))
                .size(px(16.0))
                .rounded_full()
                .bg(p.text_3)
                .into_element()
        }
    }))
    .into_element()
}

fn m3_expanded_drawer(p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(10.0))
        .px(px(16.0))
        .pt(px(4.0))
        .pb(px(16.0))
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

    // Group 1: Appearance (M3 Expressive morphing pill + Material You + two-tone discs)
    let appearance_group = m3_appearance_section(ui, p);

    // Group 2: Device & runtime (3 items: Name, Boot/Tray + Sync, Diagnostics)
    let item_name = m3_card(ExpressivePos::First, p)
        .child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::Mobile, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title("本机名称", p))
                                .child(
                                    text(move || {
                                        let name = display_name.get();
                                        if has_alias.get() {
                                            format!("{name}（自定义）")
                                        } else {
                                            format!("{name}（系统默认）")
                                        }
                                    })
                                    .text_size(px(12.5))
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
                        action_button_sm("编辑", ButtonVariant::Soft, p, move || {
                            name_draft.set(display_name.get_untracked());
                            editing_name.set(true);
                        })
                        .into_element()
                    }
                })),
        )
        .child(when(
            move || editing_name.get(),
            move || {
                m3_expanded_drawer(p)
                    .child(
                        style_input(input(), p)
                            .h(px(46.0))
                            .rounded(px(14.0))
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
                                .rounded_full()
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
                                    .rounded_full()
                                },
                            ))
                            .child(
                                action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                                    editing_name.set(false);
                                })
                                .rounded_full(),
                            ),
                    )
            },
        ));

    let item_boot_or_tray = m3_boot_or_tray_card(ui, ExpressivePos::Middle, p);
    let item_sync = m3_sync_card(ui, ExpressivePos::Middle, p);
    let item_diag = m3_nav_item(
        ExpressivePos::Last,
        UiIcon::Activity,
        "连接体检",
        "检查本机 P2P 直连、NAT 穿透与后台服务状态",
        Some(Rc::new(|| "检测".to_owned())),
        move || ui.open_diag(None),
        p,
    );

    // Group 3: Security & Advanced
    let item_backup = m3_nav_item(
        ExpressivePos::First,
        UiIcon::Shield,
        "安全、备份与退出网络",
        "加密备份包、离线恢复卡校验与退出当前私有网",
        Some(Rc::new(|| "备份与恢复".to_owned())),
        move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Backup)),
        p,
    );
    let item_advanced = m3_nav_item(
        ExpressivePos::Last,
        UiIcon::Settings,
        "进阶能力与调试",
        "远程开发、虚拟私网、实时诊断条与网络中继",
        Some(Rc::new(move || advanced_summary.get())),
        move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Advanced)),
        p,
    );

    let quit_section = m3_desktop_quit_section(ui, p);

    view()
        .flex_col()
        .w_full()
        .gap(px(18.0))
        .child(appearance_group)
        .child(
            view()
                .flex_col()
                .w_full()
                .child(m3_section_label("本机与后台", p))
                .child(
                    m3_group()
                        .child(item_name)
                        .child(item_boot_or_tray)
                        .child(item_sync)
                        .child(item_diag),
                ),
        )
        .child(
            view()
                .flex_col()
                .w_full()
                .child(m3_section_label("安全与进阶", p))
                .child(m3_group().child(item_backup).child(item_advanced)),
        )
        .child(quit_section)
        .into_element()
}

fn m3_appearance_section(ui: Ui, p: UiPalette) -> View {
    // Item 1: Morphing pill theme mode buttons (unselected 10px radius -> selected 999px full pill)
    let mode_card = m3_card(ExpressivePos::First, p).child(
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
                    .child(m3_item_title("主题模式", p))
                    .child(
                        text(move || appearance_summary(ui.theme_config.get()))
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    ),
            )
            .child(dynamic(move || {
                let active_mode = ui.theme_config.get().appearance;
                AppearanceMode::ALL.into_iter().fold(
                    view().flex_row().items_center().gap(px(8.0)).w_full(),
                    |row, mode| {
                        let selected = active_mode == mode;
                        let label = if selected {
                            format!("✓ {}", mode.label())
                        } else {
                            mode.label().to_owned()
                        };
                        row.child(
                            button()
                                .accessibility_label(Some(SharedString::from(mode.label())))
                                .flex_1()
                                .min_h(px(48.0))
                                .px(px(12.0))
                                .items_center()
                                .justify_center()
                                .when(selected, |b| {
                                    b.rounded_full()
                                        .bg(p.accent_soft)
                                        .border_1()
                                        .border_color(p.accent)
                                })
                                .when(!selected, |b| {
                                    b.rounded(px(10.0))
                                        .bg(p.bg_subtle)
                                        .border_1()
                                        .border_color(p.border)
                                        .hover(|s| s.bg(p.bg_hover))
                                })
                                .on_press(move || switch_theme_appearance(ui, mode))
                                .child(
                                    text(label)
                                        .text_size(px(13.0))
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if selected { p.accent_ink } else { p.text_2 }),
                                ),
                        )
                    },
                )
            })),
    );

    // Item 2: Dynamic Color (Material You) switch
    let material_you_card = m3_card(ExpressivePos::Middle, p).child(
        m3_row_shell()
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(m3_item_title("动态配色 (Material You)", p))
                    .child(
                        text("跟随系统壁纸自动生成协调主题色；点选下方色盘可切换预设。")
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    ),
            )
            .child(m3_switch(
                Some(SharedString::from("动态配色 (Material You)")),
                move || ui.theme_config.get().use_dynamic_system_accent,
                false,
                move |next| toggle_dynamic_accent(ui, next),
                p,
            )),
    );

    // Item 3: Two-tone split color discs
    let color_discs_card = m3_card(ExpressivePos::Last, p).child(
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
                    .child(m3_item_title("配色方案", p))
                    .child(
                        text(move || {
                            let cfg = ui.theme_config.get();
                            if cfg.use_dynamic_system_accent {
                                "动态配色".to_owned()
                            } else {
                                cfg.accent.label().to_owned()
                            }
                        })
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                    ),
            )
            .child(dynamic(move || {
                let cfg = ui.theme_config.get();
                AccentPreset::ALL.into_iter().fold(
                    view().flex_row().flex_wrap().items_center().gap(px(10.0)),
                    |row, preset| {
                        let selected = !cfg.use_dynamic_system_accent && cfg.accent == preset;
                        let primary = theme_accent_swatch(preset);
                        let secondary = theme_accent_secondary_swatch(preset);
                        row.child(
                            button()
                                .accessibility_label(Some(SharedString::from(preset.label())))
                                .size(px(48.0))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .bg(if selected { p.accent_soft } else { p.bg_subtle })
                                .when(selected, |b| b.border_2().border_color(p.accent))
                                .when(!selected, |b| {
                                    b.border_1()
                                        .border_color(p.border)
                                        .hover(|s| s.bg(p.bg_hover))
                                })
                                .on_press(move || switch_theme_accent(ui, preset))
                                .child(
                                    view()
                                        .relative()
                                        .size(px(36.0))
                                        .rounded_full()
                                        .overflow_hidden()
                                        .flex_col()
                                        .child(view().w_full().h(px(18.0)).bg(primary))
                                        .child(view().w_full().h(px(18.0)).bg(secondary))
                                        .child(selected.then(|| {
                                            view()
                                                .absolute()
                                                .inset_0()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    view()
                                                        .size(px(18.0))
                                                        .rounded_full()
                                                        .bg(p.bg_card)
                                                        .items_center()
                                                        .justify_center()
                                                        .child(
                                                            text("✓")
                                                                .text_size(px(11.0))
                                                                .font_weight(FontWeight::BOLD)
                                                                .text_color(p.accent),
                                                        ),
                                                )
                                        })),
                                ),
                        )
                    },
                )
            })),
    );

    view()
        .flex_col()
        .w_full()
        .child(m3_section_label("外观", p))
        .child(
            m3_group()
                .child(mode_card)
                .child(material_you_card)
                .child(color_discs_card),
        )
}

fn m3_boot_or_tray_card(ui: Ui, pos: ExpressivePos, p: UiPalette) -> View {
    #[cfg(target_os = "android")]
    {
        let boot_enabled = computed(move || {
            ui.state
                .with(|s| matches!(s.auto_start_on_boot, Some(Ok(true))))
        });
        let boot_ready =
            computed(move || ui.state.with(|s| matches!(s.auto_start_on_boot, Some(Ok(_)))));
        m3_card(pos, p).child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::Refresh, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title("开机自动启动", p))
                                .child(
                                    text(move || {
                                        ui.state.with(|s| {
                                            if let Some(err) = &s.auto_start_write_error {
                                                format!(
                                                    "保存失败：{}",
                                                    crate::sanitize_diagnostic_text(err)
                                                )
                                            } else if let Some(Err(err)) = &s.auto_start_on_boot {
                                                format!(
                                                    "无法读取：{}",
                                                    crate::sanitize_diagnostic_text(err)
                                                )
                                            } else {
                                                "设备重启后自动启动 MioCube 后台服务。".to_owned()
                                            }
                                        })
                                    })
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    m3_switch(
                        Some(SharedString::from("开机自动启动")),
                        move || boot_enabled.get(),
                        !boot_ready.get(),
                        move |next| ui.send(Action::SetAutoStartOnBoot(next)),
                        p,
                    )
                })),
        )
    }

    #[cfg(windows)]
    {
        m3_card(pos, p).child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::Devices, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title("关闭窗口时收入托盘常驻", p))
                                .child(
                                    text("关闭主窗口时隐藏到系统托盘并保持在线。")
                                        .text_size(px(12.5))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(m3_switch(
                    Some(SharedString::from("关闭窗口时收入托盘常驻")),
                    move || ui.close_to_tray.get(),
                    false,
                    move |next| ui.set_close_to_tray(next),
                    p,
                )),
        )
    }

    #[cfg(not(any(windows, target_os = "android")))]
    {
        m3_card(pos, p).child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::Refresh, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title("开机自动启动", p))
                                .child(
                                    text("Android 真机环境支持开机自动启动后台服务。")
                                        .text_size(px(12.5))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(m3_switch(
                    Some(SharedString::from("开机自动启动")),
                    move || ui.close_to_tray.get(),
                    true,
                    |_| (),
                    p,
                )),
        )
    }
}

fn m3_sync_card(ui: Ui, pos: ExpressivePos, p: UiPalette) -> View {
    let paused = computed(move || ui.state.with(|s| s.network_paused));
    m3_card(pos, p).child(
        m3_row_shell()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(14.0))
                    .child(m3_icon_badge(UiIcon::Network, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(m3_item_title("后台保活与同步", p))
                            .child(
                                text(move || {
                                    if paused.get() {
                                        "后台联网已暂停，保留本机身份与配置，可随时恢复。"
                                    } else {
                                        "后台节点运行中，保持跨设备实时连接与同步。"
                                    }
                                })
                                .text_size(px(12.5))
                                .text_color(p.text_2),
                            ),
                    ),
            )
            .child(m3_switch(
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

fn m3_desktop_quit_section(ui: Ui, p: UiPalette) -> Option<AnyElement> {
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    {
        let mode = computed(move || ui.state.with(|s| s.runtime_mode.clone()));
        Some(
            m3_card(ExpressivePos::Only, p)
                .child(dynamic(move || {
                    let blocker = ui.state.with(|s| s.desktop_exit_blocker());
                    let is_service = mode.get().is_service_attached();
                    let (detail, label) = if is_service {
                        (
                            "关闭桌面界面后，底层服务继续保持基础连接；重新打开即恢复。",
                            "退出应用",
                        )
                    } else {
                        ("停止本机节点并断开当前网络连接。", "退出 MioCube")
                    };
                    let btn = if blocker.is_some() {
                        crate::ui_kit::action_button_sm_disabled(label, ButtonVariant::Danger, p)
                            .rounded_full()
                    } else {
                        action_button_sm(label, ButtonVariant::Danger, p, move || ui.quit())
                            .rounded_full()
                    };
                    m3_row_shell()
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title("退出应用", p))
                                .child(
                                    text(blocker.unwrap_or(detail))
                                        .text_size(px(12.5))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(btn)
                }))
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
            text("开启后将在底部导航栏显示对应工作区，或于导航栏上方展示单行实时诊断状态条。")
                .text_size(px(13.0))
                .text_color(p.text_2)
                .px(px(4.0)),
        )
        .child(
            view()
                .flex_col()
                .w_full()
                .child(m3_section_label("工作区与诊断", p))
                .child(
                    m3_group()
                        .child(m3_card(ExpressivePos::First, p).child(
                            m3_row_shell()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(m3_icon_badge(UiIcon::Terminal, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(m3_item_title("远程开发", p))
                                                .child(
                                                    text("启用「开发」标签，管理远程终端、端口转发与本机开放端口。")
                                                        .text_size(px(12.5))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(m3_switch(
                                    Some(SharedString::from("远程开发")),
                                    move || ui.dev_lens_enabled.get(),
                                    false,
                                    move |next| ui.set_dev_lens_enabled(next),
                                    p,
                                )),
                        ))
                        .child(m3_card(ExpressivePos::Middle, p).child(
                            m3_row_shell()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(m3_icon_badge(UiIcon::Server, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(m3_item_title("虚拟私网", p))
                                                .child(
                                                    text("启用「私网」标签，管理私网设备、远端局域网与访问规则。")
                                                        .text_size(px(12.5))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(m3_switch(
                                    Some(SharedString::from("虚拟私网")),
                                    move || ui.mesh_lens_enabled.get(),
                                    false,
                                    move |next| ui.set_mesh_lens_enabled(next),
                                    p,
                                )),
                        ))
                        .child(m3_card(ExpressivePos::Last, p).child(
                            m3_row_shell()
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(m3_icon_badge(UiIcon::Activity, p))
                                        .child(
                                            view()
                                                .flex_col()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(m3_item_title("开发者实时诊断条", p))
                                                .child(
                                                    text("在底部显示单行连接状态条（服务状态、直连设备数、RTT、虚拟私网）。")
                                                        .text_size(px(12.5))
                                                        .text_color(p.text_2),
                                                ),
                                        ),
                                )
                                .child(m3_switch(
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
                    .w_full()
                    .child(m3_section_label("终端偏好", p))
                    .child(m3_card(ExpressivePos::Only, p).child(
                        view()
                            .flex_col()
                            .gap(px(10.0))
                            .px(px(16.0))
                            .py(px(14.0))
                            .child(m3_item_title("首选终端应用", p))
                            .child(
                                text("点击设备或工作区时唤起或复制命令的终端偏好。")
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                            )
                            .child(dynamic(move || {
                                let cur = ui.preferred_terminal.get();
                                TERMINAL_APP_OPTIONS.iter().fold(
                                    view().flex_row().flex_wrap().gap(px(8.0)),
                                    |row, (id, label)| {
                                        let active = cur == *id;
                                        let next_id = (*id).to_owned();
                                        let pill_text = if active {
                                            format!("✓ {label}")
                                        } else {
                                            (*label).to_owned()
                                        };
                                        row.child(
                                            button()
                                                .accessibility_label(Some(SharedString::from(
                                                    *label,
                                                )))
                                                .min_h(px(40.0))
                                                .px(px(14.0))
                                                .items_center()
                                                .justify_center()
                                                .when(active, |b| {
                                                    b.rounded_full()
                                                        .bg(p.accent_soft)
                                                        .border_1()
                                                        .border_color(p.accent)
                                                })
                                                .when(!active, |b| {
                                                    b.rounded(px(10.0))
                                                        .bg(p.bg_subtle)
                                                        .border_1()
                                                        .border_color(p.border)
                                                })
                                                .on_press(move || {
                                                    ui.set_preferred_terminal(next_id.clone())
                                                })
                                                .child(
                                                    text(pill_text)
                                                        .text_size(px(12.5))
                                                        .font_weight(if active {
                                                            FontWeight::SEMIBOLD
                                                        } else {
                                                            FontWeight::MEDIUM
                                                        })
                                                        .text_color(if active {
                                                            p.accent_ink
                                                        } else {
                                                            p.text_2
                                                        }),
                                                ),
                                        )
                                    },
                                )
                            })),
                    ))
            },
        ))
        .child(
            view()
                .flex_col()
                .w_full()
                .child(m3_section_label("网络与服务权限", p))
                .child(dynamic(move || {
                    let show_local_services =
                        ui.dev_lens_enabled.get() || ui.mesh_lens_enabled.get();
                    let relay_pos = if show_local_services {
                        ExpressivePos::First
                    } else {
                        ExpressivePos::Only
                    };
                    m3_group()
                        .child(m3_nav_item(
                            relay_pos,
                            UiIcon::Cloud,
                            "网络中继",
                            "直连受限时自动回落中继与成员协助转发",
                            Some(Rc::new(move || relay_summary.get())),
                            move || ui.navigate(Route::SettingsPage(SettingsSheetPage::Relay)),
                            p,
                        ))
                        .child(show_local_services.then(|| {
                            m3_nav_item(
                                ExpressivePos::Last,
                                UiIcon::Lock,
                                "开发与私网本机服务权限",
                                "管理远程开发服务白名单与虚拟私网入站规则",
                                Some(Rc::new(|| "管理".to_owned())),
                                move || {
                                    ui.navigate(Route::SettingsPage(
                                        SettingsSheetPage::LocalServices,
                                    ));
                                },
                                p,
                            )
                        }))
                })),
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

    let card_encrypted_backup = m3_card(ExpressivePos::First, p)
        .child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::File, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(m3_item_title("加密备份包", p))
                                .child(
                                    text("使用口令加密导出本机身份与网络状态，用于重装或迁移备份。")
                                        .text_size(px(12.5))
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
                            ButtonVariant::Soft
                        },
                        p,
                        move || backup_open.set(!backup_open.get_untracked()),
                    )
                    .rounded_full()
                    .disabled(running)
                })),
        )
        .child(when(
            move || backup_open.get(),
            move || {
                m3_expanded_drawer(p).child(encrypted_backup_form(
                    state,
                    send_backup.clone(),
                    move || backup_open.set(false),
                    p,
                ))
            },
        ));

    let card_genesis = m3_card(ExpressivePos::Middle, p)
        .child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::Key, p))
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
                                        .child(m3_item_title("创世凭证与离线恢复卡", p))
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
                                        .text_size(px(12.5))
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
                                ButtonVariant::Soft
                            },
                            p,
                            move || {
                                recovery_export_open.set(!recovery_export_open.get_untracked())
                            },
                        )
                        .rounded_full()
                    })
                })),
        )
        .child(when(
            move || holds_genesis.get() && recovery_export_open.get(),
            move || {
                let dispatch = send_recovery.clone();
                m3_expanded_drawer(p).child(recovery_save_view(
                    state,
                    move |action| dispatch(action),
                    false,
                    p,
                ))
            },
        ));

    let card_verify = m3_card(ExpressivePos::Last, p)
        .child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::Shield, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(m3_item_title("校验离线恢复卡", p))
                                .child(
                                    text("支持校验加密恢复文件或纸质恢复卡，仅离线核对不改变当前身份。")
                                        .text_size(px(12.5))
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
                            ButtonVariant::Soft
                        },
                        p,
                        move || verify_open.set(!verify_open.get_untracked()),
                    )
                    .rounded_full()
                    .disabled(running)
                })),
        )
        .child(when(
            move || verify_open.get(),
            move || {
                m3_expanded_drawer(p).child(segmented_verify_form(
                    state,
                    send_verify.clone(),
                    move || verify_open.set(false),
                    p,
                ))
            },
        ));

    let card_cli = m3_card(ExpressivePos::Only, p).child(
        view()
            .flex_col()
            .gap(px(6.0))
            .p(px(16.0))
            .child(m3_item_title("换新设备迁移、备份导入与密钥轮换", p))
            .child(
                text("当前移动端界面尚未开放备份导入、换机身份迁移与网络密钥轮换操作。如需执行这些管理操作，请在对应节点使用 miocube 命令行工具（CLI）。")
                    .text_size(px(12.5))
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
            m3_card(ExpressivePos::Only, p)
                .border_1()
                .border_color(p.red_border)
                .child(dynamic(move || {
                    if !leave_confirm_open.get() {
                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .p(px(14.0))
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("退出当前网络")))
                                    .w_full()
                                    .min_h(px(48.0))
                                    .rounded_full()
                                    .items_center()
                                    .justify_center()
                                    .bg(p.red_soft)
                                    .hover(|s| s.bg(p.red_hover))
                                    .disabled(!can_leave.get())
                                    .disabled_style(|s| s.opacity(0.45))
                                    .on_press(move || leave_confirm_open.set(true))
                                    .child(
                                        text("退出当前网络…")
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.red),
                                    ),
                            )
                            .child(when(
                                move || !can_leave.get(),
                                move || {
                                    inline_note(
                                        "管理员退出需要创世确认。本机未持有创世凭证，无法直接退出。",
                                        Tone::Amber,
                                        p,
                                    )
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
                                    .child(
                                        action_button_sm(
                                            "取消",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || leave_confirm_open.set(false),
                                        )
                                        .rounded_full(),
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
                                        .rounded_full(),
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
                .w_full()
                .child(m3_section_label("备份与恢复", p))
                .child(
                    m3_group()
                        .child(card_encrypted_backup)
                        .child(card_genesis)
                        .child(card_verify),
                ),
        )
        .child(
            view()
                .flex_col()
                .w_full()
                .child(m3_section_label("迁移说明", p))
                .child(card_cli),
        )
        .child(card_leave)
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 4: Relay / RelayFromDiag
// ---------------------------------------------------------------------------

fn relay_page(ui: Ui, p: UiPalette) -> AnyElement {
    let status_card = m3_card(ExpressivePos::First, p)
        .child(view().p(px(16.0)).child(netcheck_relay_status_view(ui.state, p)))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(16.0))
                .pb(px(14.0))
                .child(
                    text("默认自动就近选择官方中继节点，无需手动配置。")
                        .text_size(px(12.0))
                        .text_color(p.text_3)
                        .flex_1(),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            action_button_sm(
                                "刷新探测",
                                ButtonVariant::Secondary,
                                p,
                                move || ui.send(Action::RunNetcheck),
                            )
                            .rounded_full(),
                        )
                        .child(
                            action_button_sm("连接体检", ButtonVariant::Primary, p, move || {
                                ui.open_diag(None)
                            })
                            .rounded_full(),
                        ),
                ),
        );

    let member_relay_card = if !member_relay_supported() {
        m3_card(ExpressivePos::Last, p).child(
            m3_row_shell().child(
                view()
                    .flex_row()
                    .flex_1()
                    .items_center()
                    .gap(px(14.0))
                    .child(m3_icon_badge(UiIcon::Cloud, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .gap(px(2.0))
                            .child(m3_item_title("允许本机临时协助转发", p))
                            .child(
                                text("当前宿主未开放成员数据中继控制。")
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                            ),
                    ),
            ),
        )
    } else {
        let status = member_relay_status_memo(ui);
        m3_card(ExpressivePos::Last, p).child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(UiIcon::Cloud, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title("允许本机临时协助转发", p))
                                .child(
                                    text(move || match status.get() {
                                        Some(Some(_)) => {
                                            "当其他成员设备直连受限时，允许借道本机转发加密数据。"
                                        }
                                        Some(None) => "本机资源策略已禁用成员协助转发。",
                                        None => "等待链路模块就绪后读取协助转发状态。",
                                    })
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || match status.get() {
                    Some(Some(enabled)) => m3_switch(
                        Some(SharedString::from("允许本机临时协助转发")),
                        move || enabled,
                        false,
                        move |next| set_member_relay_enabled(ui, next),
                        p,
                    ),
                    _ => m3_switch(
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
        .child(m3_group().child(status_card).child(member_relay_card))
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
                (true, true) => "日常协作能力请在「本机」标签页直接管理；本页用于管理远程开发白名单与虚拟私网入站规则。",
                (true, false) => "日常协作能力请在「本机」标签页直接管理；本页用于管理远程开发服务的本机白名单放行。",
                (false, true) => "日常协作能力请在「本机」标签页直接管理；本页用于管理本机的虚拟私网入站规则。",
                (false, false) => "日常协作能力请在「本机」标签页直接管理。",
            })
            .text_size(px(13.0))
            .text_color(p.text_2)
            .px(px(4.0)),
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
            move || m3_dev_services_section(ui, services, peers, live, expanded_limit_service, p),
        ))
        .child(when(
            move || ui.mesh_lens_enabled.get(),
            move || m3_vn_inbound_section(ui, peers, live, p),
        ))
        .into_element()
}

fn m3_dev_services_section(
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
            let total = computed(move || rows.with(Vec::len));
            view()
                .flex_col()
                .w_full()
                .child(m3_section_label("远程开发服务", p))
                .child(m3_group().child(each(
                    rows,
                    |row| row.service.as_str(),
                    move |row, index| {
                        let pos = expressive_pos_for(index.get_untracked(), total.get_untracked());
                        m3_service_card(ui, row, pos, peers, live, expanded_limit_service, p)
                    },
                )))
        },
    )
    .into_element()
}

fn m3_service_card(
    ui: Ui,
    row: ReadSignal<AclServiceSummary>,
    pos: ExpressivePos,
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

    m3_card(pos, p)
        .child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(14.0))
                        .child(m3_icon_badge(icon, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title(name, p))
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
                                                "开启后，仅转发你在「开发」页白名单开放的端口（当前开放了 {count} 个本地端口）"
                                            )
                                        } else {
                                            desc.to_owned()
                                        }
                                    })
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    let disabled = !can_edit.get() || web_needs_setup.get();
                    m3_switch(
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
                m3_expanded_drawer(p)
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
                        false,
                        p,
                    ))
                    .child(serve_ports_manage_subrow(ui, service, serve_port_count, false, p))
            },
        ))
        .into_element()
}

fn m3_vn_inbound_section(
    ui: Ui,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    let state = ui.state;
    let vn_summary = vn_summary_memo(state);
    let vn_enabled = computed(move || vn_summary.with(|t| t.enabled));
    let can_save_local_acl = computed(move || state.with(|s| s.acl_view().can_save(None).is_ok()));

    let card_vn_switch = m3_card(ExpressivePos::First, p).child(
        m3_row_shell()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(14.0))
                    .child(m3_icon_badge(UiIcon::Server, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(m3_item_title("虚拟私网总开关与本机 VIP", p))
                            .child(
                                text(move || vn_summary.with(vn_status_description))
                                    .text_size(px(12.5))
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
                m3_switch(
                    Some(SharedString::from("虚拟私网总开关")),
                    move || enabled,
                    disabled,
                    move |next| ui.send(Action::SetVirtualNetworkEnabled(next)),
                    p,
                )
            })),
    );

    let card_vip_presets = when(vn_enabled, move || {
        m3_card(ExpressivePos::Middle, p).child(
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
                        .child(m3_item_title("本机 VIP 快捷入站档位", p))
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
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                )
                .child(vip_preset_buttons(ui, peers, vn_summary, can_save_local_acl, p)),
        )
    });

    let card_jump_rules = m3_nav_item(
        ExpressivePos::Last,
        UiIcon::Shield,
        "细化私网端口与局域网规则",
        "前往「私网」管理自定义端口、单设备放行与局域网出口规则",
        Some(Rc::new(|| "规则抽屉".to_owned())),
        move || ui.jump_to_mesh_rules(None),
        p,
    );

    view()
        .flex_col()
        .w_full()
        .child(m3_section_label("虚拟私网入站（本机 VIP 与局域网出口）", p))
        .child(
            m3_group()
                .child(card_vn_switch)
                .child(card_vip_presets)
                .child(card_jump_rules),
        )
        .into_element()
}

//! Android 16 Material 3 Expressive full-page Settings Tab (`Route::SettingsPage(page)`):
//! M3 TopAppBar (22px root title; 48x48 `←` touch circle on subpages),
//! 2dp-gapped Expressive segmented rounded card groups (22dp outer / 4dp inner radii, zero `›`),
//! M3 52x32 switches with `✓`, morphing pill theme mode selector, Material You dynamic color
//! toggle, two-tone split color discs, real daily subprefs, and full M3 Access Policy editor.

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
    devices_v3::host_ready,
    diag_slots::{PeerHealthTone, peer_health_badge},
    node::{
        AclService, AclServiceSummary, Action, CustomNodeCapability, CustomNodeProbeUiState,
        CustomNodeSpec, DataRelayRule, LocalNetworkPrefs, NetworkAccessPolicy,
        NetworkPolicyValidationError, OFFICIAL_CLOUDFLARE_STUN_URL, OFFICIAL_HTTPS_OBSERVER_URL,
        OFFICIAL_IRC_SIGNALING_URL, OFFICIAL_IROH_RELAY_URL, OFFICIAL_MQTT_SIGNALING_URL,
        ObservationRule, ObservationTransportKind, RelayAuthProbeOutcome, SignalingRule,
        SignalingTransportKind, Snapshot, split_url_and_token,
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
        theme_accent_secondary_swatch, theme_accent_swatch, toggle_dynamic_accent,
        verification_result_view, vip_preset_buttons, vn_rules_description, vn_status_description,
        vn_summary_memo,
    },
    shell_android_v4::m3_switch,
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
    let title = match page {
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => "接入策略",
        _ => page_title(page),
    };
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
        ExpressivePos::Only => v.rounded(px(22.0)),
        ExpressivePos::First => v.rounded_t(px(22.0)).rounded_b(px(4.0)),
        ExpressivePos::Middle => v.rounded(px(4.0)),
        ExpressivePos::Last => v.rounded_t(px(4.0)).rounded_b(px(22.0)),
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
        .child(icon_view(icon, 19.0, p.accent_ink))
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

fn m3_filled_pill_btn(
    label: impl Into<SharedString>,
    disabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label: SharedString = label.into();
    button()
        .accessibility_label(Some(label.clone()))
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.42))
        .flex_shrink_0()
        .h(px(36.0))
        .px(px(15.0))
        .rounded_full()
        .bg(p.accent)
        .hover(move |s| s.bg(p.accent_hover))
        .active(|s| s.opacity(0.86))
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.on_accent),
        )
        .into_element()
}

fn m3_tonal_pill_btn(
    label: impl Into<SharedString>,
    accent_text: bool,
    disabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label: SharedString = label.into();
    button()
        .accessibility_label(Some(label.clone()))
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.42))
        .flex_shrink_0()
        .h(px(34.0))
        .px(px(13.0))
        .rounded_full()
        .bg(p.bg_subtle)
        .hover(move |s| s.bg(p.bg_hover))
        .active(|s| s.opacity(0.84))
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if accent_text { p.accent_ink } else { p.text_1 }),
        )
        .into_element()
}

fn m3_expanded_drawer(p: UiPalette) -> View {
    let _ = p;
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
    // Group 2: Daily collaboration sub-preferences (`clipboard_allow_images`, `notification_sound_enabled`)
    let daily_subprefs = computed(move || state.with(|s| s.effective_daily_subprefs()));
    let daily_subprefs_group = view()
        .flex_col()
        .w_full()
        .child(m3_section_label("协作偏好", p))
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
                                .child(m3_icon_badge(UiIcon::Clipboard, p))
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(2.0))
                                        .child(m3_item_title("同步剪贴板图片", p))
                                        .child(
                                            text("允许在设备间同步复制的图片内容，关闭后仅同步纯文本。")
                                                .text_size(px(12.5))
                                                .text_color(p.text_2),
                                        ),
                                ),
                        )
                        .child(m3_switch(
                            Some(SharedString::from("同步剪贴板图片")),
                            move || daily_subprefs.get().clipboard_allow_images,
                            false,
                            move |next| {
                                let mut prefs =
                                    ui.state.with_untracked(|s| s.effective_daily_subprefs());
                                prefs.clipboard_allow_images = next;
                                ui.send(Action::SetDailySubprefs(prefs));
                            },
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
                                .child(m3_icon_badge(UiIcon::Bell, p))
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(2.0))
                                        .child(m3_item_title("收到提醒时播放提示音", p))
                                        .child(
                                            text("收到其他设备转发的跨设备通知提醒时播放系统提示音。")
                                                .text_size(px(12.5))
                                                .text_color(p.text_2),
                                        ),
                                ),
                        )
                        .child(m3_switch(
                            Some(SharedString::from("收到提醒时播放提示音")),
                            move || daily_subprefs.get().notification_sound_enabled,
                            false,
                            move |next| {
                                let mut prefs =
                                    ui.state.with_untracked(|s| s.effective_daily_subprefs());
                                prefs.notification_sound_enabled = next;
                                ui.send(Action::SetDailySubprefs(prefs));
                            },
                            p,
                        )),
                )),
        );

    let item_advanced = m3_nav_item(
        ExpressivePos::Last,
        UiIcon::Settings,
        "进阶能力与调试",
        "远程开发、虚拟私网、实时诊断条与接入策略",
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
        .child(daily_subprefs_group)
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
                                        .bg(p.bg_hover)
                                        .border_1()
                                        .border_color(p.border)
                                        .hover(|s| s.bg(p.accent_soft))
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
                    || false,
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
                            "接入策略",
                            "自定义服务器、数据中继、打洞信令、地址观测与本机网络选项",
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
// Subpage 4: Access Policy (`Relay` / `RelayFromDiag`)
// ---------------------------------------------------------------------------

fn normalize_url_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn is_official_url(url: &str) -> bool {
    let key = normalize_url_key(url);
    [
        OFFICIAL_IROH_RELAY_URL,
        OFFICIAL_MQTT_SIGNALING_URL,
        OFFICIAL_IRC_SIGNALING_URL,
        OFFICIAL_HTTPS_OBSERVER_URL,
        OFFICIAL_CLOUDFLARE_STUN_URL,
    ]
    .iter()
    .any(|official| normalize_url_key(official) == key)
}

fn short_host_from_url(url: &str) -> String {
    let stripped = url
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| url.trim());
    let host = stripped
        .split(['/', '?'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    host.unwrap_or("自定义服务器").to_owned()
}

fn parse_peer_verifying_key(id: &str) -> Option<VerifyingKeyId> {
    id.trim()
        .parse::<VerifyingKeyId>()
        .ok()
        .or_else(|| {
            id.trim()
                .parse::<NodeId>()
                .ok()
                .map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()))
        })
}

fn peer_display_name_for_vk(s: &Snapshot, vk: &VerifyingKeyId) -> String {
    if let Some(dev) = s
        .devices
        .iter()
        .find(|d| parse_peer_verifying_key(&d.id) == Some(*vk))
    {
        return dev
            .display_name
            .clone()
            .unwrap_or_else(|| crate::short_id(&dev.id).to_owned());
    }
    let raw = vk.to_string();
    crate::short_id(&raw).to_owned()
}

fn custom_node_label_for_url(nodes: &[CustomNodeSpec], url: &str) -> Option<String> {
    let key = normalize_url_key(url);
    nodes.iter().find_map(|n| {
        (normalize_url_key(&n.url) == key).then(|| {
            n.label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| short_host_from_url(&n.url))
        })
    })
}

fn capability_label(cap: CustomNodeCapability) -> &'static str {
    match cap {
        CustomNodeCapability::DataRelay => "数据中继",
        CustomNodeCapability::Signaling => "信令发现",
        CustomNodeCapability::Observation => "地址观测",
    }
}

fn relay_auth_outcome_meta(outcome: RelayAuthProbeOutcome) -> (&'static str, Tone) {
    match outcome {
        RelayAuthProbeOutcome::Authenticated => ("鉴权通过", Tone::Green),
        RelayAuthProbeOutcome::OpenNoTokenRequired => ("开放访问（无需密钥）", Tone::Green),
        RelayAuthProbeOutcome::AuthDenied => ("密钥验证失败", Tone::Red),
        RelayAuthProbeOutcome::Unreachable => ("节点不可达", Tone::Red),
        RelayAuthProbeOutcome::NotIrohRelay => ("非 Iroh 中继端点", Tone::Neutral),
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
    if low.starts_with("stun://") || low.starts_with("stun:") {
        ObservationTransportKind::Stun
    } else {
        ObservationTransportKind::HttpsObserve
    }
}

fn next_custom_node_id(existing: &[CustomNodeSpec], url: &str) -> String {
    let host = short_host_from_url(url);
    let slug: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(24)
        .collect();
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() {
        "node-custom".to_owned()
    } else {
        format!("node-{trimmed}")
    };
    if !existing.iter().any(|n| n.id == base) {
        return base;
    }
    for n in 2..=999usize {
        let cand = format!("{base}-{n}");
        if !existing.iter().any(|item| item.id == cand) {
            return cand;
        }
    }
    format!("{base}-extra")
}

fn sync_custom_node_into_policy(
    policy: &mut NetworkAccessPolicy,
    old_url: Option<&str>,
    node: &CustomNodeSpec,
) {
    let new_key = normalize_url_key(&node.url);
    if let Some(prev) = old_url {
        let prev_key = normalize_url_key(prev);
        if prev_key != new_key && !is_official_url(prev) {
            policy.data_relays.retain(|r| match r {
                DataRelayRule::ExternalRelay { url, .. } => normalize_url_key(url) != prev_key,
                _ => true,
            });
            policy.signaling.retain(|r| {
                r.url
                    .as_deref()
                    .is_none_or(|u| normalize_url_key(u) != prev_key)
            });
            policy
                .observation
                .retain(|r| normalize_url_key(&r.url) != prev_key);
        }
    }

    // 1. Data Relay projection
    if node.capabilities.contains(&CustomNodeCapability::DataRelay) {
        let exists = policy.data_relays.iter().any(|r| match r {
            DataRelayRule::ExternalRelay { url, .. } => normalize_url_key(url) == new_key,
            _ => false,
        });
        if !exists {
            policy.data_relays.insert(
                0,
                DataRelayRule::ExternalRelay {
                    url: node.url.clone(),
                    enabled: true,
                },
            );
        }
    } else if !is_official_url(&node.url) {
        policy.data_relays.retain(|r| match r {
            DataRelayRule::ExternalRelay { url, .. } => normalize_url_key(url) != new_key,
            _ => true,
        });
    }

    // 2. Signaling projection
    if node.capabilities.contains(&CustomNodeCapability::Signaling) {
        let exists = policy.signaling.iter().any(|r| {
            r.url
                .as_deref()
                .is_some_and(|u| normalize_url_key(u) == new_key)
        });
        if !exists {
            policy.signaling.insert(
                0,
                SignalingRule {
                    kind: infer_signaling_kind(&node.url),
                    url: Some(node.url.clone()),
                    enabled: true,
                },
            );
        }
    } else if !is_official_url(&node.url) {
        policy.signaling.retain(|r| {
            r.url
                .as_deref()
                .is_none_or(|u| normalize_url_key(u) != new_key)
        });
    }

    // 3. Observation projection
    if node
        .capabilities
        .contains(&CustomNodeCapability::Observation)
    {
        let exists = policy
            .observation
            .iter()
            .any(|r| normalize_url_key(&r.url) == new_key);
        if !exists {
            policy.observation.insert(
                0,
                ObservationRule {
                    kind: infer_observation_kind(&node.url),
                    url: node.url.clone(),
                    enabled: true,
                },
            );
        }
    } else if !is_official_url(&node.url) {
        policy
            .observation
            .retain(|r| normalize_url_key(&r.url) != new_key);
    }
}

fn remove_custom_node_from_policy(policy: &mut NetworkAccessPolicy, node_id: &str) {
    let removed_url = policy
        .custom_nodes
        .iter()
        .find(|n| n.id == node_id)
        .map(|n| n.url.clone());
    policy.custom_nodes.retain(|n| n.id != node_id);
    if let Some(url) = removed_url
        && !is_official_url(&url)
    {
        let key = normalize_url_key(&url);
        policy.data_relays.retain(|r| match r {
            DataRelayRule::ExternalRelay { url, .. } => normalize_url_key(url) != key,
            _ => true,
        });
        policy.signaling.retain(|r| {
            r.url
                .as_deref()
                .is_none_or(|u| normalize_url_key(u) != key)
        });
        policy
            .observation
            .retain(|r| normalize_url_key(&r.url) != key);
    }
}

fn m3_policy_icon_box(icon: UiIcon, enabled: bool, p: UiPalette) -> View {
    view()
        .size(px(38.0))
        .flex_shrink_0()
        .rounded(px(12.0))
        .bg(if enabled { p.accent_soft } else { p.bg_subtle })
        .items_center()
        .justify_center()
        .child(icon_view(
            icon,
            18.0,
            if enabled { p.accent_ink } else { p.text_3 },
        ))
}

fn m3_reorder_controls(
    can_up: bool,
    can_down: bool,
    on_up: impl Fn() + 'static,
    on_down: impl Fn() + 'static,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .flex_shrink_0()
        .gap(px(3.0))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("上移优先级")))
                .disabled(!can_up)
                .disabled_style(|s| s.opacity(0.30))
                .size(px(26.0))
                .rounded_full()
                .bg(p.bg_subtle)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.8))
                .items_center()
                .justify_center()
                .on_press(on_up)
                .child(
                    text("↑")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text_1),
                ),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from("下移优先级")))
                .disabled(!can_down)
                .disabled_style(|s| s.opacity(0.30))
                .size(px(26.0))
                .rounded_full()
                .bg(p.bg_subtle)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.8))
                .items_center()
                .justify_center()
                .on_press(on_down)
                .child(
                    text("↓")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text_1),
                ),
        )
}

fn relay_page(ui: Ui, p: UiPalette) -> AnyElement {
    let committed_dto = computed(move || ui.state.with(|s| s.effective_network_policy()));
    let editable = computed(move || committed_dto.with(|d| d.editable_by_local));
    let initial_dto = ui.state.with_untracked(|s| s.effective_network_policy());
    let initial_tokens: BTreeSet<String> = initial_dto
        .custom_nodes
        .iter()
        .filter(|n| n.has_auth_token)
        .map(|n| n.id.clone())
        .collect();

    let draft = signal(ui.state.with_untracked(|s| s.editable_network_policy()));
    let known_token_node_ids = signal(initial_tokens);
    let last_synced_dto = signal(initial_dto);
    let dirty = signal(false);
    let save_error: Signal<Option<String>> = signal(None);
    let peer_picker_open = signal(false);

    // Custom node Add/Edit BottomSheet state
    let editor_open = signal(false);
    let editor_node_id: Signal<Option<String>> = signal(None);
    let editor_url = signal(String::new());
    let editor_token = signal(String::new());
    let editor_label = signal(String::new());
    let editor_has_existing_token = signal(false);
    let editor_caps: Signal<BTreeSet<CustomNodeCapability>> = signal(BTreeSet::from([
        CustomNodeCapability::DataRelay,
        CustomNodeCapability::Signaling,
    ]));
    let editor_error: Signal<Option<String>> = signal(None);
    let editor_split_notice: Signal<Option<String>> = signal(None);

    // Local device network prefs (ALWAYS editable locally)
    let local_prefs = computed(move || ui.state.with(|s| s.effective_local_network_prefs()));
    let port_editing = signal(false);
    let port_draft = signal(String::new());
    let port_error: Signal<Option<String>> = signal(None);

    effect(move || {
        let latest = committed_dto.get();
        if !dirty.get_untracked() && last_synced_dto.with_untracked(|prev| prev != &latest) {
            last_synced_dto.set(latest.clone());
            let fresh = ui.state.with_untracked(|s| s.editable_network_policy());
            let tokens: BTreeSet<String> = latest
                .custom_nodes
                .iter()
                .filter(|n| n.has_auth_token)
                .map(|n| n.id.clone())
                .collect();
            known_token_node_ids.set(tokens);
            draft.set(fresh);
        }
    });

    let signaling_blocked =
        computed(move || draft.with(|pol| !pol.signaling.iter().any(|r| r.enabled)));
    let all_relays_disabled =
        computed(move || draft.with(|pol| !pol.data_relays.iter().any(DataRelayRule::is_enabled)));
    let all_obs_disabled =
        computed(move || draft.with(|pol| !pol.observation.iter().any(|r| r.enabled)));

    // 1. Genesis Authority Banner
    let authority_banner = dynamic(move || {
        let can_edit = editable.get();
        let rev = committed_dto.with(|d| d.revision);
        if can_edit {
            let blocked = signaling_blocked.get();
            let is_dirty = dirty.get();
            m3_card(ExpressivePos::Only, p)
                .child(
                    view()
                        .flex_col()
                        .gap(px(12.0))
                        .p(px(16.0))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(12.0))
                                .child(m3_icon_badge(UiIcon::Shield, p))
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
                                                .child(m3_item_title("全网接入策略", p))
                                                .child(badge("创世可编辑", Tone::Blue, p))
                                                .child((rev > 0).then(|| {
                                                    badge(format!("v{rev}"), Tone::Neutral, p)
                                                })),
                                        )
                                        .child(
                                            text("修改并保存后将自动同步至网内所有成员设备。")
                                                .text_size(px(12.5))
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
                                .child(m3_filled_pill_btn(
                                    "保存策略",
                                    blocked,
                                    move || {
                                        let pol = draft.get_untracked();
                                        match pol.validate() {
                                            Ok(()) => {
                                                save_error.set(None);
                                                dirty.set(false);
                                                ui.send(Action::SaveNetworkPolicy {
                                                    policy: pol,
                                                    confirmation: None,
                                                });
                                            }
                                            Err(NetworkPolicyValidationError::AllSignalingDisabled) => {
                                                save_error.set(Some(
                                                    "至少需保留一条启用的信令通道".to_owned(),
                                                ));
                                            }
                                            Err(err) => {
                                                save_error.set(Some(format!("策略校验失败：{err}")));
                                            }
                                        }
                                    },
                                    p,
                                ))
                                .child(m3_tonal_pill_btn(
                                    "恢复官方默认",
                                    false,
                                    false,
                                    move || {
                                        // Decision 3A: reset draft only; commit on "保存策略".
                                        let official = NetworkAccessPolicy::default_official();
                                        draft.set(official);
                                        known_token_node_ids.set(BTreeSet::new());
                                        dirty.set(true);
                                        save_error.set(None);
                                    },
                                    p,
                                ))
                                .child(is_dirty.then(|| {
                                    m3_tonal_pill_btn(
                                        "还原更改",
                                        false,
                                        false,
                                        move || {
                                            let fresh = ui
                                                .state
                                                .with_untracked(|s| s.editable_network_policy());
                                            let dto = ui
                                                .state
                                                .with_untracked(|s| s.effective_network_policy());
                                            let tokens: BTreeSet<String> = dto
                                                .custom_nodes
                                                .iter()
                                                .filter(|n| n.has_auth_token)
                                                .map(|n| n.id.clone())
                                                .collect();
                                            known_token_node_ids.set(tokens);
                                            draft.set(fresh);
                                            dirty.set(false);
                                            save_error.set(None);
                                        },
                                        p,
                                    )
                                })),
                        ),
                )
                .into_element()
        } else {
            view()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .px(px(16.0))
                .py(px(13.0))
                .rounded(px(20.0))
                .bg(p.bg_subtle)
                .border_1()
                .border_color(p.border)
                .child(icon_view(UiIcon::Lock, 18.0, p.text_2))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            text("只读策略 · 由创世管理员统一管理")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("全网接入策略已自动同步至本机；下方的「本机网络选项」仍可独立修改。")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                )
                .into_element()
        }
    });

    let save_error_banner = dynamic(move || {
        let save_err = save_error.get();
        let auth_err = committed_dto.with(|d| d.relay_auth_error.clone());
        if save_err.is_none() && auth_err.is_none() {
            return view().into_element();
        }
        view()
            .flex_col()
            .w_full()
            .gap(px(8.0))
            .child(save_err.map(|msg| {
                view()
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(16.0))
                    .bg(p.red_soft)
                    .border_1()
                    .border_color(p.red_border)
                    .child(
                        text(msg)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.red_ink),
                    )
            }))
            .child(auth_err.map(|msg| {
                view()
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(16.0))
                    .bg(p.amber_soft)
                    .border_1()
                    .border_color(p.amber_border)
                    .child(
                        text(msg)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.amber_ink),
                    )
            }))
            .into_element()
    });

    // 2. Custom Nodes Section (`自定义服务器`)
    let custom_nodes_section = view()
        .flex_col()
        .w_full()
        .gap(px(6.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(4.0))
                .child(
                    text("自定义服务器")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(when(
                    move || editable.get(),
                    move || {
                        m3_tonal_pill_btn(
                            "+ 添加服务器",
                            true,
                            false,
                            move || {
                                editor_node_id.set(None);
                                editor_url.set(String::new());
                                editor_token.set(String::new());
                                editor_label.set(String::new());
                                editor_has_existing_token.set(false);
                                editor_caps.set(BTreeSet::from([
                                    CustomNodeCapability::DataRelay,
                                    CustomNodeCapability::Signaling,
                                ]));
                                editor_error.set(None);
                                editor_split_notice.set(None);
                                ui.send(Action::ClearCustomNodeProbe);
                                editor_open.set(true);
                            },
                            p,
                        )
                    },
                )),
        )
        .child(dynamic(move || {
            let can_edit = editable.get();
            let nodes = draft.with(|pol| pol.custom_nodes.clone());
            let token_ids = known_token_node_ids.get();
            if nodes.is_empty() {
                return m3_card(ExpressivePos::Only, p)
                    .child(
                        view()
                            .px(px(16.0))
                            .py(px(14.0))
                            .child(
                                text("尚未添加自定义服务器。添加自建中继、MQTT/IRC 信令或地址观测服务器后，将自动置顶加入下方优先级表。")
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                            ),
                    )
                    .into_element();
            }

            let len = nodes.len();
            let mut grp = m3_group();
            for (idx, node) in nodes.into_iter().enumerate() {
                let pos = expressive_pos_for(idx, len);
                let has_token =
                    node.auth_token.is_some() || token_ids.contains(&node.id);
                let title_str = node
                    .label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| short_host_from_url(&node.url));
                let subtitle_str = node.url.clone();
                let caps_list: Vec<CustomNodeCapability> =
                    node.capabilities.iter().copied().collect();

                let mut chips_row = view().flex_row().flex_wrap().items_center().gap(px(6.0));
                if has_token {
                    chips_row = chips_row.child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border)
                            .child(icon_view(UiIcon::Lock, 11.0, p.text_2))
                            .child(
                                text("已配置密钥")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_2),
                            ),
                    );
                }
                for cap in caps_list {
                    chips_row = chips_row.child(badge(capability_label(cap), Tone::Blue, p));
                }

                let edit_node = node.clone();
                let edit_has_tok = has_token;
                let row_inner = view()
                    .flex_row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .px(px(16.0))
                    .py(px(13.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(m3_policy_icon_box(UiIcon::Server, true, p))
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(4.0))
                                    .child(
                                        text(title_str)
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1)
                                            .truncate(),
                                    )
                                    .child(
                                        text(subtitle_str)
                                            .text_size(px(12.0))
                                            .text_color(p.text_2)
                                            .truncate(),
                                    )
                                    .child(chips_row),
                            ),
                    )
                    .child(can_edit.then(|| {
                        m3_tonal_pill_btn(
                            "编辑",
                            true,
                            false,
                            move || {
                                editor_node_id.set(Some(edit_node.id.clone()));
                                editor_url.set(edit_node.url.clone());
                                editor_token.set(String::new());
                                editor_label.set(edit_node.label.clone().unwrap_or_default());
                                editor_has_existing_token.set(edit_has_tok);
                                editor_caps.set(edit_node.capabilities.clone());
                                editor_error.set(None);
                                editor_split_notice.set(None);
                                ui.send(Action::ClearCustomNodeProbe);
                                editor_open.set(true);
                            },
                            p,
                        )
                    }));
                grp = grp.child(m3_card(pos, p).child(row_inner));
            }
            grp.into_element()
        }));

    // 3. Table 1: Data Relay (`数据中继`)
    let data_relay_section = view()
        .flex_col()
        .w_full()
        .gap(px(6.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(4.0))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("数据中继")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent),
                        )
                        .child(
                            text("无法直连时，按优先级顺序加密中继业务数据。")
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                        ),
                )
                .child(when(
                    move || editable.get(),
                    move || {
                        dynamic(move || {
                            let preferred_count = draft.with(|pol| {
                                pol.data_relays
                                    .iter()
                                    .filter(|r| matches!(r, DataRelayRule::PreferredPeer { .. }))
                                    .count()
                            });
                            let label = if peer_picker_open.get() {
                                "收起节点".to_owned()
                            } else if preferred_count > 0 {
                                format!("优先中继节点 ({preferred_count})")
                            } else {
                                "优先中继节点".to_owned()
                            };
                            m3_tonal_pill_btn(
                                label,
                                true,
                                false,
                                move || peer_picker_open.set(!peer_picker_open.get_untracked()),
                                p,
                            )
                        })
                    },
                )),
        )
        .child(when(
            move || editable.get() && peer_picker_open.get(),
            move || {
                dynamic(move || {
                    let raw_peers: Vec<(VerifyingKeyId, String, String)> = ui.state.with(|s| {
                        s.devices
                            .iter()
                            .filter(|d| !d.own)
                            .filter_map(|d| {
                                let vk = parse_peer_verifying_key(&d.id)?;
                                let name = d
                                    .display_name
                                    .clone()
                                    .unwrap_or_else(|| crate::short_id(&d.id).to_owned());
                                Some((vk, d.id.clone(), name))
                            })
                            .collect()
                    });
                    let candidates: Vec<(VerifyingKeyId, String, String, bool)> = raw_peers
                        .into_iter()
                        .map(|(vk, peer_id, name)| {
                            let badge_info = peer_health_badge(ui, &peer_id);
                            let online = badge_info.tone != PeerHealthTone::Offline;
                            (vk, name, badge_info.label, online)
                        })
                        .collect();
                    if candidates.is_empty() {
                        return m3_card(ExpressivePos::Only, p)
                            .child(
                                view().p(px(14.0)).child(
                                    text("当前网络暂无可选的其他正式成员设备。")
                                        .text_size(px(12.5))
                                        .text_color(p.text_2),
                                ),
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
                    let len = candidates.len();
                    let mut grp = m3_group();
                    for (idx, (vk, name, path_label, online)) in candidates.into_iter().enumerate()
                    {
                        let is_selected = selected_peers.contains(&vk);
                        let pos = expressive_pos_for(idx, len);
                        let sub = if online {
                            format!("在线 · {path_label} · 设为优先中继节点")
                        } else {
                            format!("{path_label} · 上线后可协助中继")
                        };
                        grp = grp.child(
                            m3_card(pos, p).child(
                                m3_row_shell()
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(10.0))
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .child(
                                                view()
                                                    .size(px(8.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(if online {
                                                        p.green
                                                    } else {
                                                        p.dot_offline
                                                    }),
                                            )
                                            .child(
                                                view()
                                                    .flex_col()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .gap(px(2.0))
                                                    .child(
                                                        text(name.clone())
                                                            .text_size(px(14.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(p.text_1)
                                                            .truncate(),
                                                    )
                                                    .child(
                                                        text(sub)
                                                            .text_size(px(12.0))
                                                            .text_color(p.text_2)
                                                            .truncate(),
                                                    ),
                                            ),
                                    )
                                    .child(m3_switch(
                                        Some(SharedString::from(format!("优先中继节点 {name}"))),
                                        move || is_selected,
                                        false,
                                        move |next| {
                                            draft.update(|pol| {
                                                if next {
                                                    if !pol.data_relays.iter().any(|r| {
                                                        matches!(
                                                            r,
                                                            DataRelayRule::PreferredPeer { peer, .. }
                                                                if *peer == vk
                                                        )
                                                    }) {
                                                        pol.data_relays.insert(
                                                            0,
                                                            DataRelayRule::PreferredPeer {
                                                                peer: vk,
                                                                enabled: true,
                                                            },
                                                        );
                                                    }
                                                } else {
                                                    pol.data_relays.retain(|r| {
                                                        !matches!(
                                                            r,
                                                            DataRelayRule::PreferredPeer { peer, .. }
                                                                if *peer == vk
                                                        )
                                                    });
                                                }
                                            });
                                            dirty.set(true);
                                        },
                                        p,
                                    )),
                            ),
                        );
                    }
                    grp.into_element()
                })
            },
        ))
        .child(dynamic(move || {
            let can_edit = editable.get();
            let (rules, custom_nodes) =
                draft.with(|pol| (pol.data_relays.clone(), pol.custom_nodes.clone()));
            let len = rules.len();
            let mut grp = m3_group();
            for (idx, rule) in rules.into_iter().enumerate() {
                let pos = expressive_pos_for(idx, len);
                let enabled = rule.is_enabled();
                let (icon, title, subtitle) = match &rule {
                    DataRelayRule::PreferredPeer { peer, .. } => {
                        let name = ui.state.with(|s| peer_display_name_for_vk(s, peer));
                        (UiIcon::Devices, name, "优先中继节点 · 指定正式成员".to_owned())
                    }
                    DataRelayRule::ExternalRelay { url, .. } => {
                        if normalize_url_key(url) == normalize_url_key(OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "Iroh 官方中继".to_owned(),
                                format!("HTTPS 加密中继 · {}", short_host_from_url(url)),
                            )
                        } else {
                            let label = custom_node_label_for_url(&custom_nodes, url)
                                .unwrap_or_else(|| short_host_from_url(url));
                            (
                                UiIcon::Server,
                                label,
                                format!("自定义数据中继 · {url}"),
                            )
                        }
                    }
                    DataRelayRule::MemberOpportunistic { .. } => (
                        UiIcon::Network,
                        "成员协助中继（自动兜底）".to_owned(),
                        "通过已在线的其他正式成员设备加密转发".to_owned(),
                    ),
                };

                let row = view()
                    .flex_row()
                    .w_full()
                    .min_h(px(62.0))
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(11.0))
                    .opacity(if enabled { 1.0_f32 } else { 0.62_f32 })
                    .child((can_edit && len >= 2).then(|| {
                        m3_reorder_controls(
                            idx > 0,
                            idx + 1 < len,
                            move || {
                                draft.update(|pol| {
                                    if idx > 0 && idx < pol.data_relays.len() {
                                        pol.data_relays.swap(idx, idx - 1);
                                    }
                                });
                                dirty.set(true);
                            },
                            move || {
                                draft.update(|pol| {
                                    if idx + 1 < pol.data_relays.len() {
                                        pol.data_relays.swap(idx, idx + 1);
                                    }
                                });
                                dirty.set(true);
                            },
                            p,
                        )
                    }))
                    .child(m3_policy_icon_box(icon, enabled, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(title.clone())
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1)
                                    .truncate(),
                            )
                            .child(
                                text(subtitle)
                                    .text_size(px(12.0))
                                    .text_color(p.text_2)
                                    .truncate(),
                            ),
                    )
                    .child(if can_edit {
                        m3_switch(
                            Some(SharedString::from(format!("数据中继 {title}"))),
                            move || enabled,
                            false,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(r) = pol.data_relays.get_mut(idx) {
                                        match r {
                                            DataRelayRule::PreferredPeer { enabled, .. }
                                            | DataRelayRule::ExternalRelay { enabled, .. }
                                            | DataRelayRule::MemberOpportunistic { enabled } => {
                                                *enabled = next;
                                            }
                                        }
                                    }
                                });
                                dirty.set(true);
                            },
                            p,
                        )
                    } else {
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.0))
                            .text_color(p.text_3)
                            .into_element()
                    });
                grp = grp.child(m3_card(pos, p).child(row));
            }
            grp
        }))
        .child(when(
            move || all_relays_disabled.get(),
            move || {
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(16.0))
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border)
                    .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(p.amber))
                    .child(
                        text("已关闭所有数据中继（仅直连模式），严格 NAT 环境下可能无法连通。")
                            .text_size(px(12.0))
                            .text_color(p.text_2)
                            .flex_1()
                            .min_w(px(0.0)),
                    )
            },
        ));

    // 4. Table 2: Signaling (`信令与发现`) with HARD VALIDATION blocking all-off save
    let signaling_section = view()
        .flex_col()
        .w_full()
        .gap(px(6.0))
        .child(
            view()
                .flex_col()
                .px(px(4.0))
                .child(
                    text("信令与发现")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(
                    text("直连前按顺序交换加密握手与候选地址，不传输业务数据。")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ),
        )
        .child(dynamic(move || {
            let can_edit = editable.get();
            let (rules, custom_nodes) =
                draft.with(|pol| (pol.signaling.clone(), pol.custom_nodes.clone()));
            let len = rules.len();
            let mut grp = m3_group();
            for (idx, rule) in rules.into_iter().enumerate() {
                let pos = expressive_pos_for(idx, len);
                let enabled = rule.enabled;
                let (icon, title, subtitle) = match rule.kind {
                    SignalingTransportKind::IrohRelay => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IROH_RELAY_URL);
                        if normalize_url_key(url) == normalize_url_key(OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "Iroh 官方信令".to_owned(),
                                format!("HTTPS 加密信令 · {}", short_host_from_url(url)),
                            )
                        } else {
                            let label = custom_node_label_for_url(&custom_nodes, url)
                                .unwrap_or_else(|| short_host_from_url(url));
                            (UiIcon::Server, label, format!("自定义中继信令 · {url}"))
                        }
                    }
                    SignalingTransportKind::MemberRelay => (
                        UiIcon::Devices,
                        "成员中继信令".to_owned(),
                        "经由在线正式成员设备转发加密信令".to_owned(),
                    ),
                    SignalingTransportKind::Mqtt => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_MQTT_SIGNALING_URL);
                        if normalize_url_key(url) == normalize_url_key(OFFICIAL_MQTT_SIGNALING_URL)
                        {
                            (
                                UiIcon::Activity,
                                "内置加密 MQTT 信令".to_owned(),
                                format!("TLS 加密主题信令 · {}", short_host_from_url(url)),
                            )
                        } else {
                            let label = custom_node_label_for_url(&custom_nodes, url)
                                .unwrap_or_else(|| short_host_from_url(url));
                            (UiIcon::Server, label, format!("自定义 MQTT 信令 · {url}"))
                        }
                    }
                    SignalingTransportKind::Irc => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IRC_SIGNALING_URL);
                        if normalize_url_key(url) == normalize_url_key(OFFICIAL_IRC_SIGNALING_URL) {
                            (
                                UiIcon::Bell,
                                "内置加密 IRC 信令".to_owned(),
                                format!("TLS 加密频道信令 · {}", short_host_from_url(url)),
                            )
                        } else {
                            let label = custom_node_label_for_url(&custom_nodes, url)
                                .unwrap_or_else(|| short_host_from_url(url));
                            (UiIcon::Server, label, format!("自定义 IRC 信令 · {url}"))
                        }
                    }
                };

                let row = view()
                    .flex_row()
                    .w_full()
                    .min_h(px(62.0))
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(11.0))
                    .opacity(if enabled { 1.0_f32 } else { 0.62_f32 })
                    .child((can_edit && len >= 2).then(|| {
                        m3_reorder_controls(
                            idx > 0,
                            idx + 1 < len,
                            move || {
                                draft.update(|pol| {
                                    if idx > 0 && idx < pol.signaling.len() {
                                        pol.signaling.swap(idx, idx - 1);
                                    }
                                });
                                dirty.set(true);
                            },
                            move || {
                                draft.update(|pol| {
                                    if idx + 1 < pol.signaling.len() {
                                        pol.signaling.swap(idx, idx + 1);
                                    }
                                });
                                dirty.set(true);
                            },
                            p,
                        )
                    }))
                    .child(m3_policy_icon_box(icon, enabled, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(title.clone())
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1)
                                    .truncate(),
                            )
                            .child(
                                text(subtitle)
                                    .text_size(px(12.0))
                                    .text_color(p.text_2)
                                    .truncate(),
                            ),
                    )
                    .child(if can_edit {
                        m3_switch(
                            Some(SharedString::from(format!("信令通道 {title}"))),
                            move || enabled,
                            false,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(r) = pol.signaling.get_mut(idx) {
                                        r.enabled = next;
                                    }
                                });
                                dirty.set(true);
                                if next {
                                    save_error.set(None);
                                }
                            },
                            p,
                        )
                    } else {
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.0))
                            .text_color(p.text_3)
                            .into_element()
                    });
                grp = grp.child(m3_card(pos, p).child(row));
            }
            grp
        }))
        .child(when(
            move || signaling_blocked.get(),
            move || {
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(11.0))
                    .rounded(px(16.0))
                    .bg(p.red_soft)
                    .border_1()
                    .border_color(p.red_border)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .flex_1()
                            .min_w(px(160.0))
                            .child(icon_view(UiIcon::Warning, 16.0, p.red_ink))
                            .child(
                                text("至少需保留一条启用的信令通道")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.red_ink),
                            ),
                    )
                    .child(when(
                        move || editable.get(),
                        move || {
                            m3_tonal_pill_btn(
                                "恢复默认信令",
                                true,
                                false,
                                move || {
                                    draft.update(|pol| {
                                        for r in &mut pol.signaling {
                                            if matches!(
                                                r.kind,
                                                SignalingTransportKind::IrohRelay
                                                    | SignalingTransportKind::Mqtt
                                            ) {
                                                r.enabled = true;
                                            }
                                        }
                                        if !pol.signaling.iter().any(|r| r.enabled) {
                                            if let Some(first) = pol.signaling.first_mut() {
                                                first.enabled = true;
                                            }
                                        }
                                    });
                                    dirty.set(true);
                                    save_error.set(None);
                                },
                                p,
                            )
                        },
                    ))
            },
        ));

    // 5. Table 3: Observation (`地址观测`)
    let observation_section = view()
        .flex_col()
        .w_full()
        .gap(px(6.0))
        .child(
            view()
                .flex_col()
                .px(px(4.0))
                .child(
                    text("地址观测")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(
                    text("按顺序观测公网 IP 与端口映射，提升跨网 P2P 直连成功率。")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ),
        )
        .child(dynamic(move || {
            let can_edit = editable.get();
            let (rules, custom_nodes) =
                draft.with(|pol| (pol.observation.clone(), pol.custom_nodes.clone()));
            let len = rules.len();
            let mut grp = m3_group();
            for (idx, rule) in rules.into_iter().enumerate() {
                let pos = expressive_pos_for(idx, len);
                let enabled = rule.enabled;
                let (icon, title, subtitle) = match rule.kind {
                    ObservationTransportKind::HttpsObserve => {
                        if normalize_url_key(&rule.url)
                            == normalize_url_key(OFFICIAL_HTTPS_OBSERVER_URL)
                        {
                            (
                                UiIcon::Shield,
                                "HTTPS 加密观测".to_owned(),
                                format!("官方主观测 · {}", short_host_from_url(&rule.url)),
                            )
                        } else {
                            let label = custom_node_label_for_url(&custom_nodes, &rule.url)
                                .unwrap_or_else(|| short_host_from_url(&rule.url));
                            (
                                UiIcon::Server,
                                label,
                                format!("自定义 HTTPS 观测 · {}", rule.url),
                            )
                        }
                    }
                    ObservationTransportKind::IrohQad => {
                        if normalize_url_key(&rule.url)
                            == normalize_url_key(OFFICIAL_IROH_RELAY_URL)
                        {
                            (
                                UiIcon::Activity,
                                "QUIC 加密地址观测".to_owned(),
                                format!("Iroh 官方节点 · {}", short_host_from_url(&rule.url)),
                            )
                        } else {
                            let label = custom_node_label_for_url(&custom_nodes, &rule.url)
                                .unwrap_or_else(|| short_host_from_url(&rule.url));
                            (
                                UiIcon::Server,
                                label,
                                format!("自定义 QUIC 观测 · {}", rule.url),
                            )
                        }
                    }
                    ObservationTransportKind::Stun => {
                        if normalize_url_key(&rule.url)
                            == normalize_url_key(OFFICIAL_CLOUDFLARE_STUN_URL)
                        {
                            (
                                UiIcon::Cloud,
                                "Cloudflare STUN".to_owned(),
                                format!("标准 STUN 观测 · {}", short_host_from_url(&rule.url)),
                            )
                        } else {
                            let label = custom_node_label_for_url(&custom_nodes, &rule.url)
                                .unwrap_or_else(|| short_host_from_url(&rule.url));
                            (UiIcon::Server, label, format!("自定义 STUN · {}", rule.url))
                        }
                    }
                };

                let row = view()
                    .flex_row()
                    .w_full()
                    .min_h(px(62.0))
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(11.0))
                    .opacity(if enabled { 1.0_f32 } else { 0.62_f32 })
                    .child((can_edit && len >= 2).then(|| {
                        m3_reorder_controls(
                            idx > 0,
                            idx + 1 < len,
                            move || {
                                draft.update(|pol| {
                                    if idx > 0 && idx < pol.observation.len() {
                                        pol.observation.swap(idx, idx - 1);
                                    }
                                });
                                dirty.set(true);
                            },
                            move || {
                                draft.update(|pol| {
                                    if idx + 1 < pol.observation.len() {
                                        pol.observation.swap(idx, idx + 1);
                                    }
                                });
                                dirty.set(true);
                            },
                            p,
                        )
                    }))
                    .child(m3_policy_icon_box(icon, enabled, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(title.clone())
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1)
                                    .truncate(),
                            )
                            .child(
                                text(subtitle)
                                    .text_size(px(12.0))
                                    .text_color(p.text_2)
                                    .truncate(),
                            ),
                    )
                    .child(if can_edit {
                        m3_switch(
                            Some(SharedString::from(format!("地址观测 {title}"))),
                            move || enabled,
                            false,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(r) = pol.observation.get_mut(idx) {
                                        r.enabled = next;
                                    }
                                });
                                dirty.set(true);
                            },
                            p,
                        )
                    } else {
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.0))
                            .text_color(p.text_3)
                            .into_element()
                    });
                grp = grp.child(m3_card(pos, p).child(row));
            }
            grp
        }))
        .child(when(
            move || all_obs_disabled.get(),
            move || {
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(16.0))
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border)
                    .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(p.amber))
                    .child(
                        text("已关闭所有地址观测，跨网直连率可能下降（局域网不受影响）。")
                            .text_size(px(12.0))
                            .text_color(p.text_2)
                            .flex_1()
                            .min_w(px(0.0)),
                    )
            },
        ));

    // 6. Local Device Network Options (`本机网络选项` - ALWAYS editable locally!)
    let local_port_card = m3_card(ExpressivePos::First, p)
        .child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(12.0))
                        .child(m3_icon_badge(UiIcon::Link, p))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(m3_item_title("固定监听端口 (UDP/TCP)", p))
                                .child(
                                    text(move || {
                                        local_prefs
                                            .get()
                                            .listen_port
                                            .map(|port| format!("当前已固定端口 {port}（UDP/TCP 共用）"))
                                            .unwrap_or_else(|| {
                                                "当前自动分配 · 有公网 IP 或端口映射时可固定".to_owned()
                                            })
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    if port_editing.get() {
                        m3_tonal_pill_btn(
                            "收起",
                            false,
                            false,
                            move || {
                                port_editing.set(false);
                                port_error.set(None);
                            },
                            p,
                        )
                    } else {
                        m3_tonal_pill_btn(
                            "修改",
                            true,
                            false,
                            move || {
                                let cur = local_prefs.get_untracked().listen_port;
                                port_draft.set(
                                    cur.map(|v| v.to_string()).unwrap_or_else(|| "4433".to_owned()),
                                );
                                port_error.set(None);
                                port_editing.set(true);
                            },
                            p,
                        )
                    }
                })),
        )
        .child(when(
            move || port_editing.get(),
            move || {
                m3_expanded_drawer(p)
                    .child(
                        style_input(input(), p)
                            .h(px(46.0))
                            .rounded(px(14.0))
                            .label("固定监听端口")
                            .placeholder("1024–65535（UDP/TCP 共用），留空恢复自动")
                            .value(move || port_draft.get())
                            .on_change(move |value: &str| {
                                port_draft.set(value.to_owned());
                                port_error.set(None);
                            }),
                    )
                    .child(dynamic(move || {
                        port_error.get().map(|err| {
                            text(err)
                                .text_size(px(12.0))
                                .text_color(p.red_ink)
                                .px(px(4.0))
                        })
                    }))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .child(m3_filled_pill_btn(
                                "保存端口",
                                false,
                                move || {
                                    let raw = port_draft.get_untracked();
                                    let trimmed = raw.trim();
                                    let parsed = if trimmed.is_empty() {
                                        Ok(None)
                                    } else {
                                        match trimmed.parse::<u16>() {
                                            Ok(port) if port >= 1024 => Ok(Some(port)),
                                            _ => Err("请输入 1024–65535 之间的有效端口号".to_owned()),
                                        }
                                    };
                                    match parsed {
                                        Ok(next_port) => {
                                            let cur = local_prefs.get_untracked();
                                            ui.send(Action::SaveLocalNetworkPrefs(
                                                LocalNetworkPrefs {
                                                    listen_port: next_port,
                                                    pause_member_relay_on_metered: cur
                                                        .pause_member_relay_on_metered,
                                                },
                                            ));
                                            port_error.set(None);
                                            port_editing.set(false);
                                        }
                                        Err(msg) => port_error.set(Some(msg)),
                                    }
                                },
                                p,
                            ))
                            .child(when(
                                move || local_prefs.get().listen_port.is_some(),
                                move || {
                                    m3_tonal_pill_btn(
                                        "恢复自动",
                                        false,
                                        false,
                                        move || {
                                            let cur = local_prefs.get_untracked();
                                            ui.send(Action::SaveLocalNetworkPrefs(
                                                LocalNetworkPrefs {
                                                    listen_port: None,
                                                    pause_member_relay_on_metered: cur
                                                        .pause_member_relay_on_metered,
                                                },
                                            ));
                                            port_error.set(None);
                                            port_editing.set(false);
                                        },
                                        p,
                                    )
                                },
                            )),
                    )
            },
        ));

    let metered_pause_card = m3_card(ExpressivePos::Middle, p).child(
        m3_row_shell()
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(12.0))
                    .child(m3_icon_badge(UiIcon::Mobile, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(m3_item_title("计量网络暂停成员中继", p))
                            .child(
                                text("使用蜂窝流量或计费热点时，暂停本机为其他设备提供中继转发。")
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            )
            .child(m3_switch(
                Some(SharedString::from("计量网络暂停成员中继")),
                move || local_prefs.get().pause_member_relay_on_metered,
                false,
                move |next| {
                    let cur = local_prefs.get_untracked();
                    ui.send(Action::SaveLocalNetworkPrefs(LocalNetworkPrefs {
                        listen_port: cur.listen_port,
                        pause_member_relay_on_metered: next,
                    }));
                },
                p,
            )),
    );

    let member_relay_card = if !member_relay_supported() {
        m3_card(ExpressivePos::Middle, p).child(
            m3_row_shell().child(
                view()
                    .flex_row()
                    .flex_1()
                    .items_center()
                    .gap(px(12.0))
                    .child(m3_icon_badge(UiIcon::Cloud, p))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .gap(px(2.0))
                            .child(m3_item_title("允许本机临时协助转发", p))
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
        m3_card(ExpressivePos::Middle, p).child(
            m3_row_shell()
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(12.0))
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
                                            "当其他成员直连受限时，允许借道本机转发加密数据。"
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

    let status_card = m3_card(ExpressivePos::Last, p)
        .child(view().p(px(16.0)).child(netcheck_relay_status_view(ui.state, p)))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .px(px(16.0))
                .pb(px(14.0))
                .child(m3_tonal_pill_btn(
                    "刷新探测",
                    false,
                    false,
                    move || ui.send(Action::RunNetcheck),
                    p,
                ))
                .child(m3_filled_pill_btn(
                    "连接体检",
                    false,
                    move || ui.open_diag(None),
                    p,
                )),
        );

    let local_network_section = view()
        .flex_col()
        .w_full()
        .gap(px(6.0))
        .child(
            view()
                .flex_col()
                .px(px(4.0))
                .child(
                    text("本机网络选项")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(
                    text("仅对当前设备生效，不随全网接入策略同步。")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ),
        )
        .child(
            m3_group()
                .child(local_port_card)
                .child(metered_pause_card)
                .child(member_relay_card)
                .child(status_card),
        );

    // 7. M3 ModalBottomSheet for Add/Edit Custom Node
    let node_editor_sheet = when(
        move || editor_open.get(),
        move || {
            let close_editor = move || {
                editor_open.set(false);
                ui.send(Action::ClearCustomNodeProbe);
            };

            let is_edit = computed(move || editor_node_id.with(Option::is_some));
            let probe_state = computed(move || ui.state.with(|s| s.custom_node_probe.clone()));
            let last_auto_probe = signal(None::<crate::node::CustomNodeProbeResult>);

            effect(move || {
                let probe = probe_state.get();
                if let CustomNodeProbeUiState::Ready(res) = probe
                    && last_auto_probe.get_untracked().as_ref() != Some(&res)
                {
                    last_auto_probe.set(Some(res.clone()));
                    if !res.detected_capabilities.is_empty() {
                        editor_caps.set(res.detected_capabilities.into_iter().collect());
                    }
                }
            });

            let caps_chips = dynamic(move || {
                let current_caps = editor_caps.get();
                let mut row = view().flex_row().flex_wrap().items_center().gap(px(8.0));
                for cap in [
                    CustomNodeCapability::DataRelay,
                    CustomNodeCapability::Signaling,
                    CustomNodeCapability::Observation,
                ] {
                    let selected = current_caps.contains(&cap);
                    let label = if selected {
                        format!("✓ {}", capability_label(cap))
                    } else {
                        capability_label(cap).to_owned()
                    };
                    row = row.child(
                        button()
                            .accessibility_label(Some(SharedString::from(capability_label(cap))))
                            .selected(selected)
                            .min_h(px(48.0))
                            .px(px(14.0))
                            .items_center()
                            .justify_center()
                            .when(selected, |b| {
                                b.rounded_full().bg(p.accent_soft)
                            })
                            .when(!selected, |b| {
                                b.rounded(px(10.0))
                                    .bg(p.bg_hover)
                                    .border_1()
                                    .border_color(p.border)
                            })
                            .active(|s| s.opacity(0.84))
                            .on_press(move || {
                                editor_caps.update(|set| {
                                    if set.contains(&cap) {
                                        set.remove(&cap);
                                    } else {
                                        set.insert(cap);
                                    }
                                });
                            })
                            .child(
                                text(label)
                                    .text_size(px(12.0))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected { p.accent_ink } else { p.text_2 }),
                            ),
                    );
                }
                row
            });

            let probe_result_box = dynamic(move || match probe_state.get() {
                CustomNodeProbeUiState::Idle => None,
                CustomNodeProbeUiState::Probing { url } => Some(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(10.0))
                        .rounded(px(14.0))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .child(icon_view(UiIcon::Refresh, 15.0, p.accent))
                        .child(
                            text(format!("正在探测 {url} 节点能力…"))
                                .text_size(px(12.0))
                                .text_color(p.text_2)
                                .truncate(),
                        )
                        .into_element(),
                ),
                CustomNodeProbeUiState::Failed(err) => Some(
                    view()
                        .px(px(12.0))
                        .py(px(10.0))
                        .rounded(px(14.0))
                        .bg(p.red_soft)
                        .border_1()
                        .border_color(p.red_border)
                        .child(
                            text(format!(
                                "探测失败：{}",
                                crate::diagnostics::sanitize_diagnostic_text(&err)
                            ))
                            .text_size(px(12.0))
                            .text_color(p.red_ink),
                        )
                        .into_element(),
                ),
                CustomNodeProbeUiState::Ready(res) => {
                    let detected_caps = res.detected_capabilities.clone();
                    let has_detected = !detected_caps.is_empty();
                    let mut meta_row = view().flex_row().flex_wrap().items_center().gap(px(6.0));
                    if let Some(auth) = res.relay_auth {
                        let (lbl, tone) = relay_auth_outcome_meta(auth);
                        meta_row = meta_row.child(badge(lbl, tone, p));
                    }
                    if let Some(rtt) = res.rtt_ms {
                        meta_row = meta_row.child(badge(format!("RTT {rtt} ms"), Tone::Neutral, p));
                    }
                    if let Some(addr) = &res.observed_addr {
                        meta_row =
                            meta_row.child(badge(format!("观测地址 {addr}"), Tone::Blue, p));
                    }

                    let mut detected_row =
                        view().flex_row().flex_wrap().items_center().gap(px(6.0));
                    for cap in [
                        CustomNodeCapability::DataRelay,
                        CustomNodeCapability::Signaling,
                        CustomNodeCapability::Observation,
                    ] {
                        let ok = res.detected_capabilities.contains(&cap);
                        detected_row = detected_row.child(badge(
                            format!("{} {}", if ok { "✓" } else { "—" }, capability_label(cap)),
                            if ok { Tone::Green } else { Tone::Neutral },
                            p,
                        ));
                    }

                    Some(
                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded(px(14.0))
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        text("节点探测结果")
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_1),
                                    )
                                    .child(has_detected.then(|| {
                                        let adopt_caps = detected_caps.clone();
                                        m3_tonal_pill_btn(
                                            "采纳探测能力",
                                            true,
                                            false,
                                            move || editor_caps.set(adopt_caps.clone()),
                                            p,
                                        )
                                    })),
                            )
                            .child(meta_row)
                            .child(detected_row)
                            .child(res.detail.map(|detail| {
                                text(crate::diagnostics::sanitize_diagnostic_text(&detail))
                                    .text_size(px(11.5))
                                    .text_color(p.text_2)
                            }))
                            .into_element(),
                    )
                }
            });

            dialog()
                .label(
                    if is_edit.get_untracked() {
                        "编辑自定义服务器"
                    } else {
                        "添加自定义服务器"
                    }
                    .to_owned(),
                )
                .animation(ModalAnimation::None)
                .on_cancel(move || close_editor())
                .child(
                    view()
                        .size_full()
                        .flex_col()
                        .items_center()
                        .justify_end()
                        .child(
                            view()
                                .absolute()
                                .inset_0()
                                .bg(crate::theme_v4::m3_bottom_sheet_scrim_bg())
                                .focusable(false)
                                .accessible(false)
                                .on_press(move || close_editor()),
                        )
                        .child(
                            view()
                                .w_full()
                                .max_w(px(560.0))
                                .max_h(relative(0.88))
                                .rounded_t(px(28.0))
                                .bg(p.bg_canvas)
                                .border_t_1()
                                .border_t_color(p.border)
                                .overflow_hidden()
                                .flex_col()
                                // Pure M3 32x4dp centered drag handle (NO iOS top-right [×])
                                .child(
                                    view()
                                        .w_full()
                                        .flex_shrink_0()
                                        .pt(px(12.0))
                                        .pb(px(8.0))
                                        .items_center()
                                        .child(
                                            view()
                                                .w(px(32.0))
                                                .h(px(4.0))
                                                .rounded_full()
                                                .bg(p.border_strong),
                                        ),
                                )
                                .child(
                                    scroll()
                                        .min_h(px(0.0))
                                        .flex_shrink(1.0)
                                        .child(
                                            view()
                                                .flex_col()
                                                .gap(px(12.0))
                                                .px(px(18.0))
                                                .pt(px(2.0))
                                                .pb(px(24.0))
                                                .child(
                                                    text(move || {
                                                        if is_edit.get() {
                                                            "编辑自定义服务器"
                                                        } else {
                                                            "添加自定义服务器"
                                                        }
                                                    })
                                                    .text_size(px(18.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_1),
                                                )
                                                .child(
                                                    text("输入服务器地址（支持粘贴含 ?token= 链接，将自动剥离密钥），并可实时探测节点能力。")
                                                        .text_size(px(12.0))
                                                        .text_color(p.text_2),
                                                )
                                                .child(
                                                    view()
                                                        .flex_col()
                                                        .gap(px(6.0))
                                                        .child(
                                                            text("服务器地址")
                                                                .text_size(px(12.0))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(p.text_2),
                                                        )
                                                        .child(
                                                            style_input(input(), p)
                                                                .h(px(46.0))
                                                                .rounded(px(14.0))
                                                                .label("服务器地址")
                                                                .placeholder("https://、mqtts://、ircs:// 或 stun://")
                                                                .value(move || editor_url.get())
                                                                .on_change(move |value: &str| {
                                                                    if value.contains('?')
                                                                        && let Ok((clean, Some(tok))) =
                                                                            split_url_and_token(value)
                                                                    {
                                                                        editor_url.set(clean);
                                                                        editor_token.set(
                                                                            tok.as_str().to_owned(),
                                                                        );
                                                                        editor_split_notice.set(Some(
                                                                            "已自动分离 URL 中的访问密钥并填入密钥栏"
                                                                                .to_owned(),
                                                                        ));
                                                                        editor_error.set(None);
                                                                        return;
                                                                    }
                                                                    editor_url.set(value.to_owned());
                                                                    editor_error.set(None);
                                                                }),
                                                        )
                                                        .child(dynamic(move || {
                                                            editor_split_notice.get().map(|msg| {
                                                                text(msg)
                                                                    .text_size(px(11.5))
                                                                    .text_color(p.accent_ink)
                                                            })
                                                        })),
                                                )
                                                .child(
                                                    view()
                                                        .flex_col()
                                                        .gap(px(6.0))
                                                        .child(
                                                            text("访问密钥（选填）")
                                                                .text_size(px(12.0))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(p.text_2),
                                                        )
                                                        .child(
                                                            style_input(input(), p)
                                                                .h(px(46.0))
                                                                .rounded(px(14.0))
                                                                .label("访问密钥")
                                                                .masked(true)
                                                                .placeholder(
                                                                    if editor_has_existing_token
                                                                        .get_untracked()
                                                                    {
                                                                        "已保存，留空保持不变"
                                                                    } else {
                                                                        "选填，仅用于私有中继鉴权"
                                                                    },
                                                                )
                                                                .value(move || editor_token.get())
                                                                .on_change(move |value: &str| {
                                                                    editor_token
                                                                        .set(value.to_owned());
                                                                    editor_error.set(None);
                                                                }),
                                                        ),
                                                )
                                                .child(
                                                    view()
                                                        .flex_col()
                                                        .gap(px(6.0))
                                                        .child(
                                                            text("显示名称（选填）")
                                                                .text_size(px(12.0))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(p.text_2),
                                                        )
                                                        .child(
                                                            style_input(input(), p)
                                                                .h(px(46.0))
                                                                .rounded(px(14.0))
                                                                .label("显示名称")
                                                                .placeholder("默认使用域名")
                                                                .value(move || editor_label.get())
                                                                .on_change(move |value: &str| {
                                                                    editor_label
                                                                        .set(value.to_owned());
                                                                }),
                                                        ),
                                                )
                                                .child(
                                                    view()
                                                        .flex_col()
                                                        .gap(px(6.0))
                                                        .child(
                                                            view()
                                                                .flex_row()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap(px(8.0))
                                                                .child(
                                                                    text("节点能力")
                                                                        .text_size(px(12.0))
                                                                        .font_weight(
                                                                            FontWeight::MEDIUM,
                                                                        )
                                                                        .text_color(p.text_2),
                                                                )
                                                                .child(m3_tonal_pill_btn(
                                                                    "探测节点能力",
                                                                    true,
                                                                    false,
                                                                    move || {
                                                                        let raw_url = editor_url
                                                                            .get_untracked();
                                                                        match split_url_and_token(
                                                                            &raw_url,
                                                                        ) {
                                                                            Ok((
                                                                                clean_url,
                                                                                extracted,
                                                                            )) => {
                                                                                if let Some(tok) =
                                                                                    &extracted
                                                                                {
                                                                                    editor_url.set(
                                                                                        clean_url
                                                                                            .clone(
                                                                                            ),
                                                                                    );
                                                                                    editor_token
                                                                                        .set(
                                                                                            tok.as_str()
                                                                                                .to_owned(),
                                                                                        );
                                                                                }
                                                                                let manual =
                                                                                    editor_token
                                                                                        .get_untracked();
                                                                                let auth_token = if !manual
                                                                                    .trim()
                                                                                    .is_empty()
                                                                                {
                                                                                    Some(
                                                                                        manual
                                                                                            .trim()
                                                                                            .to_owned(),
                                                                                    )
                                                                                } else {
                                                                                    extracted.map(
                                                                                        |s| {
                                                                                            s.as_str()
                                                                                                .to_owned()
                                                                                        },
                                                                                    )
                                                                                };
                                                                                editor_error
                                                                                    .set(None);
                                                                                ui.send(
                                                                                    Action::ProbeCustomNode {
                                                                                        url: clean_url,
                                                                                        auth_token,
                                                                                    },
                                                                                );
                                                                            }
                                                                            Err(err) => {
                                                                                editor_error
                                                                                    .set(Some(err));
                                                                            }
                                                                        }
                                                                    },
                                                                    p,
                                                                )),
                                                        )
                                                        .child(caps_chips),
                                                )
                                                .child(probe_result_box)
                                                .child(dynamic(move || {
                                                    editor_error.get().map(|err| {
                                                        view()
                                                            .px(px(12.0))
                                                            .py(px(8.0))
                                                            .rounded(px(12.0))
                                                            .bg(p.red_soft)
                                                            .border_1()
                                                            .border_color(p.red_border)
                                                            .child(
                                                                text(err)
                                                                    .text_size(px(12.0))
                                                                    .text_color(p.red_ink),
                                                            )
                                                    })
                                                }))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap(px(8.0))
                                                        .pt(px(4.0))
                                                        .child(when(
                                                            move || is_edit.get(),
                                                            move || {
                                                                action_button_sm(
                                                                    "移除节点",
                                                                    ButtonVariant::Danger,
                                                                    p,
                                                                    move || {
                                                                        if let Some(id) =
                                                                            editor_node_id
                                                                                .get_untracked()
                                                                        {
                                                                            draft.update(|pol| {
                                                                                remove_custom_node_from_policy(
                                                                                    pol, &id,
                                                                                );
                                                                            });
                                                                            known_token_node_ids
                                                                                .update(|set| {
                                                                                    set.remove(&id);
                                                                                });
                                                                            dirty.set(true);
                                                                        }
                                                                        close_editor();
                                                                    },
                                                                )
                                                                .rounded_full()
                                                            },
                                                        ))
                                                        .child(
                                                            view()
                                                                .flex_row()
                                                                .items_center()
                                                                .gap(px(8.0))
                                                                .child(m3_tonal_pill_btn(
                                                                    "取消",
                                                                    false,
                                                                    false,
                                                                    move || close_editor(),
                                                                    p,
                                                                ))
                                                                .child(dynamic(move || {
                                                                    let probe = probe_state.get();
                                                                    let cur_url = editor_url.get();
                                                                    let editing = is_edit.get();
                                                                    let probed_ok = matches!(
                                                                        &probe,
                                                                        CustomNodeProbeUiState::Ready(res)
                                                                            if !res.detected_capabilities.is_empty()
                                                                                && normalize_url_key(&res.canonical_url)
                                                                                    == normalize_url_key(&cur_url)
                                                                    );
                                                                    let probe_failed = matches!(
                                                                        &probe,
                                                                        CustomNodeProbeUiState::Failed(_)
                                                                    ) || matches!(
                                                                        &probe,
                                                                        CustomNodeProbeUiState::Ready(res)
                                                                            if res.detected_capabilities.is_empty()
                                                                    );
                                                                    let btn_label = if editing {
                                                                        "更新节点"
                                                                    } else if probed_ok {
                                                                        "添加节点"
                                                                    } else if probe_failed {
                                                                        "仍要添加"
                                                                    } else {
                                                                        "探测并添加"
                                                                    };
                                                                    m3_filled_pill_btn(
                                                                        btn_label,
                                                                        false,
                                                                        move || {
                                                                            let raw_url = editor_url
                                                                                .get_untracked();
                                                                            let (clean_url, extracted) =
                                                                                match split_url_and_token(
                                                                                    &raw_url,
                                                                                ) {
                                                                                    Ok(v) => v,
                                                                                    Err(err) => {
                                                                                        editor_error
                                                                                            .set(Some(
                                                                                                err,
                                                                                            ));
                                                                                        return;
                                                                                    }
                                                                                };
                                                                            if !editing && !probed_ok && !probe_failed {
                                                                                let manual = editor_token.get_untracked();
                                                                                let auth_token = if !manual.trim().is_empty() {
                                                                                    Some(manual.trim().to_owned())
                                                                                } else {
                                                                                    extracted.map(|s| s.as_str().to_owned())
                                                                                };
                                                                                editor_error.set(Some(
                                                                                    "正在探测节点能力，探测完成后即可添加（若暂未上线可在探测结束后点击「仍要添加」）。"
                                                                                        .to_owned(),
                                                                                ));
                                                                                ui.send(Action::ProbeCustomNode {
                                                                                    url: clean_url,
                                                                                    auth_token,
                                                                                });
                                                                                return;
                                                                            }
                                                                        let caps = editor_caps
                                                                            .get_untracked();
                                                                        if caps.is_empty() {
                                                                            editor_error.set(Some(
                                                                                "请至少勾选一项节点能力"
                                                                                    .to_owned(),
                                                                            ));
                                                                            return;
                                                                        }
                                                                        let label_raw =
                                                                            editor_label
                                                                                .get_untracked();
                                                                        let label = (!label_raw
                                                                            .trim()
                                                                            .is_empty())
                                                                        .then(|| {
                                                                            label_raw
                                                                                .trim()
                                                                                .to_owned()
                                                                        });
                                                                        let tok_raw = editor_token
                                                                            .get_untracked();
                                                                        let new_secret: Option<
                                                                            LocalApiSecret,
                                                                        > = if !tok_raw
                                                                            .trim()
                                                                            .is_empty()
                                                                        {
                                                                            Some(
                                                                                LocalApiSecret::from(
                                                                                    tok_raw
                                                                                        .trim()
                                                                                        .to_owned(),
                                                                                ),
                                                                            )
                                                                        } else {
                                                                            extracted
                                                                        };

                                                                        let editing_id =
                                                                            editor_node_id
                                                                                .get_untracked();
                                                                        draft.update(|pol| {
                                                                            if let Some(id) =
                                                                                editing_id.clone()
                                                                            {
                                                                                let prev_url = pol
                                                                                    .custom_nodes
                                                                                    .iter()
                                                                                    .find(|n| {
                                                                                        n.id == id
                                                                                    })
                                                                                    .map(|n| {
                                                                                        n.url
                                                                                            .clone()
                                                                                    });
                                                                                let updated = if let Some(
                                                                                    existing,
                                                                                ) = pol
                                                                                    .custom_nodes
                                                                                    .iter_mut()
                                                                                    .find(|n| {
                                                                                        n.id == id
                                                                                    })
                                                                                {
                                                                                    existing.url =
                                                                                        clean_url
                                                                                            .clone(
                                                                                            );
                                                                                    existing.label =
                                                                                        label;
                                                                                    if let Some(s) =
                                                                                        new_secret
                                                                                            .clone()
                                                                                    {
                                                                                        existing
                                                                                            .auth_token =
                                                                                            Some(s);
                                                                                    }
                                                                                    existing
                                                                                        .capabilities =
                                                                                        caps;
                                                                                    Some(
                                                                                        existing
                                                                                            .clone(),
                                                                                    )
                                                                                } else {
                                                                                    None
                                                                                };
                                                                                if let Some(node) =
                                                                                    updated
                                                                                {
                                                                                    if new_secret
                                                                                        .is_some()
                                                                                    {
                                                                                        known_token_node_ids
                                                                                            .update(|set| {
                                                                                                set.insert(node.id.clone());
                                                                                            });
                                                                                    }
                                                                                    sync_custom_node_into_policy(
                                                                                        pol,
                                                                                        prev_url.as_deref(),
                                                                                        &node,
                                                                                    );
                                                                                }
                                                                            } else {
                                                                                let id =
                                                                                    next_custom_node_id(
                                                                                        &pol.custom_nodes,
                                                                                        &clean_url,
                                                                                    );
                                                                                let node =
                                                                                    CustomNodeSpec {
                                                                                        id: id
                                                                                            .clone(
                                                                                            ),
                                                                                        url: clean_url,
                                                                                        label,
                                                                                        auth_token:
                                                                                            new_secret
                                                                                                .clone(),
                                                                                        capabilities:
                                                                                            caps,
                                                                                    };
                                                                                if new_secret
                                                                                    .is_some()
                                                                                {
                                                                                    known_token_node_ids
                                                                                        .update(|set| {
                                                                                            set.insert(id);
                                                                                        });
                                                                                }
                                                                                sync_custom_node_into_policy(
                                                                                    pol,
                                                                                    None,
                                                                                    &node,
                                                                                );
                                                                                pol.custom_nodes
                                                                                    .push(node);
                                                                            }
                                                                        });
                                                                        dirty.set(true);
                                                                        save_error.set(None);
                                                                        close_editor();
                                                                    },
                                                                    p,
                                                                )
                                                                })),
                                                        ),
                                                ),
                                        ),
                                ),
                        ),
                )
                .into_element()
        },
    );

    view()
        .flex_col()
        .w_full()
        .gap(px(16.0))
        .child(authority_banner)
        .child(save_error_banner)
        .child(custom_nodes_section)
        .child(data_relay_section)
        .child(signaling_section)
        .child(observation_section)
        .child(local_network_section)
        .child(node_editor_sheet)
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

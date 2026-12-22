//! Apple-style single-layer Settings Sheet (v4) with 5 subpages:
//! `Root`, `LocalServices`, `Relay`, `Backup`, and `Advanced`.

use std::{path::PathBuf, rc::Rc};

use miocube_types::{
    NodeId, VerifyingKeyId,
    device::DeviceAction,
    host_ipc::{LocalApiNetcheckSummary, LocalApiSecret, RelayProbeOutcome, ServeRuleProtocol},
    virtual_network::{
        SubnetOfferApproval, VirtualNetworkProto, VirtualNetworkRuleEffect,
        VirtualNetworkSelectorDto,
    },
};
use nsh_base::input;
use nsh_base::button;
use nsh_core::{
    Color,
    element::{dynamic, each, pick_paths, pick_save_path, when},
    file_dialog::{FileFilter, OpenDialog, SaveDialog},
    prelude::*,
};

use crate::{
    Overlay, Route, SettingsSheetPage, Ui,
    devices_v3::{device_name, host_ready},
    node::{
        AclService, AclServiceSummary, Action, BackupExportState, NetcheckReport, NetcheckState,
        RecoveryCardSource, Snapshot, VerifyRecoveryOutcome,
    },
    recovery_v3::{button_row, recovery_save_view},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, ProgressTone, Tone, UiPalette, action_button, action_button_sm,
        action_button_xs, apple_group_card, apple_list_row, apple_seg_bar, apple_seg_item,
        apple_sheet, badge, grouped_node_id, inline_note, ios_switch, password_strength_score,
        progress_bar, section_block_header,
    },
};

#[cfg(all(
    not(target_os = "android"),
    any(windows, test, not(feature = "host-runtime")),
    feature = "host-runtime"
))]
use miocube_native::native_client::FileReceiveFolder;
#[cfg(all(not(target_os = "android"), not(feature = "host-runtime")))]
use miocube_types::host_ipc::FileReceiveFolderDto as FileReceiveFolder;

/// Render the single-layer Settings Sheet for the active subpage.
pub(crate) fn render(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> AnyElement {
    let title = match page {
        SettingsSheetPage::Root => "设置",
        SettingsSheetPage::LocalServices => "本机共享与权限",
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => "网络中继",
        SettingsSheetPage::Backup => "安全、备份与退出网络",
        SettingsSheetPage::Advanced => "进阶能力与调试",
    };

    let back: Option<(String, Rc<dyn Fn()>)> = match page {
        SettingsSheetPage::Root => None,
        SettingsSheetPage::Relay => Some((
            "进阶能力与调试".to_owned(),
            Rc::new(move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Advanced)))),
        )),
        SettingsSheetPage::RelayFromDiag => Some((
            "连接体检".to_owned(),
            Rc::new(move || ui.overlay.set(Some(Overlay::Diag))),
        )),
        _ => Some((
            "设置".to_owned(),
            Rc::new(move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Root)))),
        )),
    };

    let body = match page {
        SettingsSheetPage::Root => root_page(ui, p),
        SettingsSheetPage::LocalServices => local_services_page(ui, p),
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => relay_page(ui, p),
        SettingsSheetPage::Backup => backup_page(ui, p),
        SettingsSheetPage::Advanced => advanced_page(ui, p),
    };

    apple_sheet(title, 480.0, back, move || ui.close_overlay(), p)
        .child(body)
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 1: Root (1 card × 5 rows + subtle Advanced entry at bottom)
// ---------------------------------------------------------------------------

fn root_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let editing_name = signal(false);
    let name_draft = signal(String::new());
    let chosen_folder_label = signal(None::<String>);

    let display_name = computed(move || {
        state.with(|s| {
            s.display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "本机".to_owned())
        })
    });
    let has_alias = computed(move || state.with(|s| s.has_device_alias));

    let enabled_services_text = computed(move || {
        let dev_enabled = ui.dev_lens_enabled.get();
        state.with(|s| {
            let Some(acl) = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
            else {
                return "查看服务权限".to_owned();
            };
            if dev_enabled {
                let enabled = acl.services.iter().filter(|entry| entry.enabled).count();
                let total = acl.services.len().max(9);
                format!("已开启 {enabled} / {total} 项")
            } else {
                let enabled = acl
                    .services
                    .iter()
                    .filter(|entry| is_daily_service(entry.service) && entry.enabled)
                    .count();
                format!("已开启 {enabled} / 5 项")
            }
        })
    });

    let advanced_summary_text = computed(move || {
        let mut active = Vec::new();
        if ui.dev_lens_enabled.get() {
            active.push("远程开发");
        }
        if ui.mesh_lens_enabled.get() {
            active.push("虚拟私网");
        }
        if ui.developer_debug.get() {
            active.push("诊断条");
        }
        if active.is_empty() {
            "默认关闭".to_owned()
        } else {
            active.join(" · ")
        }
    });

    // Row 1: Local device name (inline rename + reset to system default)
    let row_name = view()
        .flex_col()
        .w_full()
        .child(
            apple_list_row(p, false)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("本机名称", p))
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
                )
                .child(dynamic(move || {
                    if editing_name.get() {
                        action_button_xs("收起", ButtonVariant::Ghost, p, move || {
                            editing_name.set(false);
                        })
                        .into_element()
                    } else {
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(has_alias.get().then(|| {
                                action_button_xs("恢复默认", ButtonVariant::Ghost, p, move || {
                                    ui.send(Action::UseSystemName);
                                })
                            }))
                            .child(action_button_xs("编辑", ButtonVariant::Secondary, p, move || {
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
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .pb(px(12.0))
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
                                let trimmed_non_empty =
                                    !name_draft.with(|v| v.trim().is_empty());
                                action_button(
                                    "保存名称",
                                    ButtonVariant::Primary,
                                    trimmed_non_empty,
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

    // Row 2: File save location
    let row_folder = receive_folder_row(ui, chosen_folder_label, p);

    // Row 3: Close to tray (desktop) / auto-start on boot (Android)
    let row_tray = tray_or_boot_row(ui, p);

    // Row 4: Local services & permissions (subtitle adapts cleanly when Dev is off)
    let row_services = button()
        .accessibility_label(Some(SharedString::from("本机共享与权限")))
        .w_full()
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .on_press(move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::LocalServices))))
        .child(
            apple_list_row(p, true)
                .w_full()
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("本机共享与权限", p))
                        .child(
                            text(move || {
                                if ui.dev_lens_enabled.get() {
                                    "管理日常协作与远程开发服务放行"
                                } else {
                                    "远程桌面、键鼠、剪贴板、文件与通知"
                                }
                            })
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            text(move || enabled_services_text.get())
                                .text_size(px(12.0))
                                .text_color(p.text_3),
                        )
                        .child(text("›").text_size(px(16.0)).text_color(p.text_3)),
                ),
        );

    // Row 5: Security, backup & leave network
    let row_backup = nav_row(
        "安全、备份与退出网络",
        Some("加密备份、离线恢复卡校验与退出当前网络"),
        || "备份与恢复".to_owned(),
        true,
        move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Backup))),
        p,
    );

    // Subtle footer entry: Advanced capabilities & debugging
    let advanced_entry = button()
        .accessibility_label(Some(SharedString::from("进阶能力与调试")))
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(11.0))
        .rounded(px(12.0))
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .on_press(move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Advanced))))
        .child(
            text("进阶能力与调试")
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    text(move || advanced_summary_text.get())
                        .text_size(px(12.0))
                        .text_color(p.text_3),
                )
                .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
        );

    view()
        .flex_col()
        .gap(px(12.0))
        .child(
            apple_group_card(p)
                .child(row_name)
                .child(row_folder)
                .child(row_tray)
                .child(row_services)
                .child(row_backup),
        )
        .child(advanced_entry)
        .into_element()
}

fn receive_folder_row(ui: Ui, chosen_folder_label: Signal<Option<String>>, p: UiPalette) -> View {
    #[cfg(all(
        not(target_os = "android"),
        any(windows, test, not(feature = "host-runtime"))
    ))]
    {
        let subtitle = computed(move || {
            if let Some(path) = chosen_folder_label.get() {
                return path;
            }
            ui.state.with(|s| {
                if let Some(offer) = s.files.inbound_offer()
                    && let Some(dest) = offer.save_destination
                {
                    return dest;
                }
                "系统下载目录".to_owned()
            })
        });
        let owner = ui.owner;
        let on_change_folder = move || {
            owner.run(|| {
                spawn(async move {
                    let dialog = OpenDialog::folders().title("选择文件保存位置");
                    match pick_paths(dialog).await {
                        Ok(Some(paths)) => {
                            if let Some(path) = paths.into_iter().next() {
                                let label = crate::shell_path(&path).display().to_string();
                                let _ = chosen_folder_label.try_set(Some(label));
                                ui.send(Action::Files(crate::shares::Action::SetReceiveFolder(
                                    chosen_directory(path),
                                )));
                                ui.show_toast("已更新文件保存位置".to_owned());
                            }
                        }
                        Ok(None) => (),
                        Err(error) => {
                            ui.message.set(format!(
                                "无法打开文件夹选择窗口：{}",
                                crate::sanitize_diagnostic_text(&error.to_string())
                            ));
                        }
                    }
                });
            });
        };
        apple_list_row(p, true)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(row_title("文件保存位置", p))
                    .child(
                        text(move || subtitle.get())
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(when(
                        move || chosen_folder_label.with(Option::is_some),
                        move || {
                            action_button_xs("恢复默认", ButtonVariant::Ghost, p, move || {
                                chosen_folder_label.set(None);
                                ui.send(Action::Files(crate::shares::Action::SetReceiveFolder(
                                    FileReceiveFolder::SystemDownloads,
                                )));
                                ui.show_toast("已恢复系统下载目录".to_owned());
                            })
                        },
                    ))
                    .child(action_button_xs(
                        "更改…",
                        ButtonVariant::Secondary,
                        p,
                        on_change_folder,
                    )),
            )
    }

    #[cfg(not(all(
        not(target_os = "android"),
        any(windows, test, not(feature = "host-runtime"))
    )))]
    {
        let _ = (ui, chosen_folder_label);
        apple_list_row(p, true).child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(2.0))
                .child(row_title("文件保存位置", p))
                .child(
                    text("由当前宿主系统下载目录管理")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                ),
        )
    }
}

#[cfg(all(
    not(target_os = "android"),
    any(windows, test, not(feature = "host-runtime")),
    feature = "host-runtime"
))]
fn chosen_directory(path: PathBuf) -> FileReceiveFolder {
    FileReceiveFolder::ChosenDirectory(path)
}

#[cfg(all(not(target_os = "android"), not(feature = "host-runtime")))]
fn chosen_directory(path: PathBuf) -> FileReceiveFolder {
    FileReceiveFolder::ChosenDirectory { path }
}

fn tray_or_boot_row(ui: Ui, p: UiPalette) -> View {
    #[cfg(windows)]
    {
        let is_service = computed(move || ui.state.with(|s| s.runtime_mode.is_service_attached()));
        apple_list_row(p, true)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(row_title("关闭窗口时收入托盘常驻", p))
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
            )
            .child(ios_switch(
                Some(SharedString::from("关闭窗口时收入托盘常驻")),
                move || ui.close_to_tray.get(),
                false,
                false,
                move |next| ui.set_close_to_tray(next),
                p,
            ))
    }

    #[cfg(target_os = "android")]
    {
        let boot_enabled = computed(move || {
            ui.state
                .with(|s| matches!(s.auto_start_on_boot, Some(Ok(true))))
        });
        let boot_ready =
            computed(move || ui.state.with(|s| matches!(s.auto_start_on_boot, Some(Ok(_)))));
        apple_list_row(p, true)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(row_title("开机自动启动", p))
                    .child(
                        text(move || {
                            ui.state.with(|s| {
                                if let Some(err) = &s.auto_start_write_error {
                                    format!("保存失败：{}", crate::sanitize_diagnostic_text(err))
                                } else if let Some(Err(err)) = &s.auto_start_on_boot {
                                    format!("无法读取：{}", crate::sanitize_diagnostic_text(err))
                                } else {
                                    "设备重启后自动启动 MioCube 后台服务。".to_owned()
                                }
                            })
                        })
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                    ),
            )
            .child(dynamic(move || {
                ios_switch(
                    Some(SharedString::from("开机自动启动")),
                    move || boot_enabled.get(),
                    !boot_ready.get(),
                    false,
                    move |next| ui.send(Action::SetAutoStartOnBoot(next)),
                    p,
                )
            }))
    }

    #[cfg(not(any(windows, target_os = "android")))]
    {
        apple_list_row(p, true)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(row_title("关闭窗口时收入托盘常驻", p))
                    .child(
                        text("仅桌面托盘宿主支持收入系统托盘。")
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    ),
            )
            .child(ios_switch(
                Some(SharedString::from("关闭窗口时收入托盘常驻")),
                move || ui.close_to_tray.get(),
                true,
                false,
                move |_| (),
                p,
            ))
    }
}

fn nav_row(
    title: &'static str,
    subtitle: Option<&'static str>,
    trailing: impl Fn() -> String + 'static,
    border_top: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .on_press(on_press)
        .child(
            apple_list_row(p, border_top)
                .w_full()
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title(title, p))
                        .child(subtitle.map(|line| {
                            text(line).text_size(px(12.0)).text_color(p.text_2)
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            text(trailing)
                                .text_size(px(12.0))
                                .text_color(p.text_3),
                        )
                        .child(text("›").text_size(px(16.0)).text_color(p.text_3)),
                ),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 2: LocalServices (Daily 5 + Dev 4, inline peer pills, host mute)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
struct PeerChoice {
    id: NodeId,
    name: String,
}

fn local_verifying_key(s: &Snapshot) -> Option<VerifyingKeyId> {
    s.devices
        .iter()
        .find(|d| d.own)
        .and_then(|d| d.id.parse::<NodeId>().ok())
        .map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()))
}

pub(crate) fn acl_peer_allowed(
    members_default_allow: bool,
    peer_rules: &std::collections::BTreeMap<NodeId, bool>,
    peer: &NodeId,
) -> bool {
    if members_default_allow {
        peer_rules.get(peer) != Some(&false)
    } else {
        peer_rules.get(peer) == Some(&true)
    }
}

fn is_daily_service(service: AclService) -> bool {
    matches!(
        service,
        AclService::DesktopStream
            | AclService::DesktopInput
            | AclService::Clipboard
            | AclService::Files
            | AclService::Notifications
    )
}

fn local_services_page(ui: Ui, p: UiPalette) -> AnyElement {
    use AclService::*;
    let state = ui.state;
    let services = computed(move || {
        state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .map(|acl| acl.services.clone())
                .unwrap_or_default()
        })
    });
    let peers = computed(move || {
        state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| {
                    Some(PeerChoice {
                        id: d.id.parse().ok()?,
                        name: device_name(d),
                    })
                })
                .collect::<Vec<_>>()
        })
    });
    let live = computed(move || state.with(host_ready));

    // Auto-load local virtual network ACL only when Mesh lens & virtual network are enabled.
    let vn_acl_requested = signal(false);
    effect(move || {
        let mesh_on = ui.mesh_lens_enabled.get();
        let (enabled, needs_refresh) = state.with(|s| {
            if !mesh_on {
                return (false, false);
            }
            let Some(vn) = s.virtual_network.as_ref() else {
                return (false, false);
            };
            if !vn.enabled {
                return (false, false);
            }
            let local_vk = local_verifying_key(s);
            let has_local_rules = s
                .acl_view()
                .rules()
                .is_some_and(|acl| Some(acl.provider) == local_vk);
            (true, !has_local_rules)
        });
        if !enabled {
            vn_acl_requested.set(false);
        } else if needs_refresh && !vn_acl_requested.get_untracked() {
            vn_acl_requested.set(true);
            ui.send(Action::RefreshVirtualNetworkAcl { provider: None });
        }
    });

    let expanded_limit_service: Signal<Option<AclService>> = signal(None);

    let daily_order: &'static [AclService] =
        &[DesktopStream, DesktopInput, Clipboard, Files, Notifications];
    let dev_order: &'static [AclService] = &[TcpForward, UdpForward, Terminal, Web];

    view()
        .flex_col()
        .gap(px(14.0))
        .child(
            text(move || {
                if ui.dev_lens_enabled.get() {
                    "日常协作服务开启即对同网正式成员自动可用，可单独限制某台设备；开发服务按白名单放行。"
                } else {
                    "总开关开启即对同网设备自动可用，可按需单独限制某台设备。"
                }
            })
            .text_size(px(12.5))
            .text_color(p.text_2),
        )
        .child(when(
            move || services.with(Vec::is_empty),
            move || {
                inline_note(
                    "等待宿主同步本机共享服务列表…",
                    Tone::Neutral,
                    p,
                )
            },
        ))
        .child(service_group_section(
            "日常协作服务",
            daily_order,
            ui,
            services,
            peers,
            live,
            expanded_limit_service,
            p,
        ))
        .child(when(
            move || ui.dev_lens_enabled.get(),
            move || {
                service_group_section(
                    "远程开发服务",
                    dev_order,
                    ui,
                    services,
                    peers,
                    live,
                    expanded_limit_service,
                    p,
                )
            },
        ))
        .child(when(
            move || ui.mesh_lens_enabled.get(),
            move || virtual_network_inbound_section(ui, peers, live, p),
        ))
        .into_element()
}

fn service_group_section(
    title: &'static str,
    order: &'static [AclService],
    ui: Ui,
    services: Memo<Vec<AclServiceSummary>>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    expanded_limit_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> AnyElement {
    let rows = computed(move || {
        services.with(|all| {
            order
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
                .gap(px(6.0))
                .child(section_block_header(title, p))
                .child(apple_group_card(p).child(each(
                    rows,
                    |row| row.service.as_str(),
                    move |row, index| {
                        service_item_row(ui, row, index, peers, live, expanded_limit_service, p)
                    },
                )))
        },
    )
    .into_element()
}

fn service_item_row(
    ui: Ui,
    row: ReadSignal<AclServiceSummary>,
    index: ReadSignal<usize>,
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
    let serve_port_count = computed(move || {
        if !matches!(service, AclService::TcpForward | AclService::UdpForward) {
            return 0usize;
        }
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.serve_rules.as_deref())
                .map(|rules| {
                    rules
                        .iter()
                        .filter(|r| {
                            r.enabled
                                && match service {
                                    AclService::TcpForward => {
                                        r.protocol != ServeRuleProtocol::Udp
                                    }
                                    AclService::UdpForward => {
                                        r.protocol == ServeRuleProtocol::Udp
                                    }
                                    _ => false,
                                }
                        })
                        .count()
                })
                .unwrap_or(0)
        })
    });

    view()
        .flex_col()
        .w_full()
        .when(index.get_untracked() > 0, |v| {
            v.border_t_1().border_t_color(p.border)
        })
        .child(
            apple_list_row(p, false)
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            view()
                                .size(px(28.0))
                                .flex_shrink_0()
                                .rounded(px(8.0))
                                .bg(p.bg_subtle)
                                .items_center()
                                .justify_center()
                                .child(icon_view(icon, 15.0, p.text_2)),
                        )
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title(name, p))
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
                                                "开启后，仅转发你在「开发」页白名单开放的端口（当前在「开发」页开放了 {count} 个本地端口）"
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
                    ios_switch(
                        Some(SharedString::from(format!("{name}开关"))),
                        move || enabled_sig.get(),
                        disabled,
                        false,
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
        // Per-device ACL rules whenever the service is enabled:
        // - Daily 5 with `members_default_allow`: subtractive summary + denied recovery pills +
        //   on-demand expandable drawer for limiting specific peers.
        // - Legacy whitelist mode (`!members_default_allow`) or Dev 4: inline peer pills.
        .child(when(
            move || enabled_sig.get(),
            move || {
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .pb(px(12.0))
                    .child(
                        when(
                            move || is_subtractive.get(),
                            move || {
                                view()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .child(
                                                text("已对同网正式成员自动开启")
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_2),
                                            )
                                            .child(dynamic(move || {
                                                let expanded = is_limit_expanded.get();
                                                action_button_xs(
                                                    if expanded {
                                                        "收起"
                                                    } else {
                                                        "限制特定设备 ›"
                                                    },
                                                    ButtonVariant::Ghost,
                                                    p,
                                                    move || {
                                                        if expanded {
                                                            expanded_limit_service.set(None);
                                                        } else {
                                                            expanded_limit_service
                                                                .set(Some(service));
                                                        }
                                                    },
                                                )
                                            })),
                                    )
                                    .child(
                                        when(
                                            move || denied_peers.with(Vec::is_empty),
                                            move || {
                                                text("当前无单独限制的设备")
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_3)
                                                    .into_element()
                                            },
                                        )
                                        .otherwise(move || {
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(each(
                                                    denied_peers,
                                                    |peer| peer.id,
                                                    move |peer, _| {
                                                        let peer_id =
                                                            peer.with_untracked(|x| x.id);
                                                        let peer_name =
                                                            peer.with_untracked(|x| x.name.clone());
                                                        dynamic(move || {
                                                            let editable = can_edit.get();
                                                            button()
                                                                .accessibility_label(Some(
                                                                    SharedString::from(format!(
                                                                        "恢复允许 {peer_name} 使用{name}"
                                                                    )),
                                                                ))
                                                                .px(px(10.0))
                                                                .py(px(4.0))
                                                                .rounded_full()
                                                                .border_1()
                                                                .border_color(p.red_border)
                                                                .bg(p.red_soft)
                                                                .disabled(!editable)
                                                                .on_press(move || {
                                                                    ui.send(
                                                                        Action::SetLocalServicePeerRule {
                                                                            service,
                                                                            peer: peer_id,
                                                                            allowed: true,
                                                                        },
                                                                    );
                                                                })
                                                                .child(
                                                                    text(format!(
                                                                        "✕ {peer_name} · 点击恢复"
                                                                    ))
                                                                    .text_size(px(12.0))
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(p.red_ink),
                                                                )
                                                        })
                                                    },
                                                ))
                                                .into_element()
                                        }),
                                    )
                                    .child(when(
                                        move || is_limit_expanded.get(),
                                        move || {
                                            view()
                                                .flex_col()
                                                .gap(px(6.0))
                                                .pt(px(8.0))
                                                .border_t_1()
                                                .border_t_color(p.border)
                                                .child(
                                                    text("点击下方同网成员可单独禁止其使用此服务：")
                                                        .text_size(px(11.5))
                                                        .text_color(p.text_3),
                                                )
                                                .child(when(
                                                    move || peers.with(Vec::is_empty),
                                                    move || {
                                                        text("暂无其他成员设备")
                                                            .text_size(px(11.5))
                                                            .text_color(p.text_3)
                                                    },
                                                ))
                                                .child(when(
                                                    move || {
                                                        !peers.with(Vec::is_empty)
                                                            && allowed_peers.with(Vec::is_empty)
                                                    },
                                                    move || {
                                                        text("其余同网成员均已在上方单独限制")
                                                            .text_size(px(11.5))
                                                            .text_color(p.text_3)
                                                    },
                                                ))
                                                .child(when(
                                                    move || !allowed_peers.with(Vec::is_empty),
                                                    move || {
                                                        view()
                                                            .flex_row()
                                                            .flex_wrap()
                                                            .items_center()
                                                            .gap(px(6.0))
                                                            .child(each(
                                                                allowed_peers,
                                                                |peer| peer.id,
                                                                move |peer, _| {
                                                                    let peer_id = peer
                                                                        .with_untracked(|x| x.id);
                                                                    let peer_name = peer
                                                                        .with_untracked(|x| {
                                                                            x.name.clone()
                                                                        });
                                                                    dynamic(move || {
                                                                        let editable =
                                                                            can_edit.get();
                                                                        button()
                                                                            .accessibility_label(
                                                                                Some(
                                                                                    SharedString::from(
                                                                                        format!(
                                                                                            "禁止 {peer_name} 使用{name}"
                                                                                        ),
                                                                                    ),
                                                                                ),
                                                                            )
                                                                            .px(px(10.0))
                                                                            .py(px(4.0))
                                                                            .rounded_full()
                                                                            .border_1()
                                                                            .border_color(p.border)
                                                                            .bg(p.bg_subtle)
                                                                            .disabled(!editable)
                                                                            .on_press(move || {
                                                                                ui.send(
                                                                                    Action::SetLocalServicePeerRule {
                                                                                        service,
                                                                                        peer: peer_id,
                                                                                        allowed: false,
                                                                                    },
                                                                                );
                                                                            })
                                                                            .child(
                                                                                text(format!(
                                                                                    "禁止 {peer_name}"
                                                                                ))
                                                                                .text_size(px(12.0))
                                                                                .text_color(
                                                                                    p.text_2,
                                                                                ),
                                                                            )
                                                                    })
                                                                },
                                                            ))
                                                    },
                                                ))
                                        },
                                    ))
                                    .into_element()
                            },
                        )
                        .otherwise(move || {
                            view()
                                .flex_col()
                                .gap(px(8.0))
                                .child(
                                    text(move || {
                                        if is_daily_service(service) {
                                            "当前为白名单模式，点击下方设备可放行或收回权限："
                                        } else {
                                            "点击下方设备放行或收回权限："
                                        }
                                    })
                                    .text_size(px(11.5))
                                    .text_color(p.text_3),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(when(
                                            move || peers.with(Vec::is_empty),
                                            move || {
                                                text("暂无其他成员设备")
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_3)
                                            },
                                        ))
                                        .child(each(
                                            peers,
                                            |peer| peer.id,
                                            move |peer, _| {
                                                let peer_id = peer.with_untracked(|x| x.id);
                                                let peer_name =
                                                    peer.with_untracked(|x| x.name.clone());
                                                let peer_state = computed(move || {
                                                    row.with(|r| {
                                                        let allowed = acl_peer_allowed(
                                                            r.members_default_allow,
                                                            &r.peer_rules,
                                                            &peer_id,
                                                        );
                                                        let subtractive_denied =
                                                            r.members_default_allow
                                                                && r.peer_rules.get(&peer_id)
                                                                    == Some(&false);
                                                        (allowed, subtractive_denied)
                                                    })
                                                });
                                                dynamic(move || {
                                                    let (is_allowed, is_denied) = peer_state.get();
                                                    let editable = can_edit.get();
                                                    let label = if is_allowed {
                                                        format!("✓ {peer_name}")
                                                    } else if is_denied {
                                                        format!("✕ {peer_name} · 已禁止")
                                                    } else {
                                                        peer_name.clone()
                                                    };
                                                    button()
                                                        .accessibility_label(Some(
                                                            SharedString::from(if is_allowed {
                                                                format!(
                                                                    "禁止 {peer_name} 使用{name}"
                                                                )
                                                            } else {
                                                                format!(
                                                                    "放行 {peer_name} 使用{name}"
                                                                )
                                                            }),
                                                        ))
                                                        .px(px(10.0))
                                                        .py(px(4.0))
                                                        .rounded_full()
                                                        .border_1()
                                                        .border_color(if is_allowed {
                                                            p.accent_border
                                                        } else if is_denied {
                                                            p.red_border
                                                        } else {
                                                            p.border
                                                        })
                                                        .bg(if is_allowed {
                                                            p.accent_soft
                                                        } else if is_denied {
                                                            p.red_soft
                                                        } else {
                                                            p.bg_subtle
                                                        })
                                                        .disabled(!editable)
                                                        .on_press(move || {
                                                            ui.send(
                                                                Action::SetLocalServicePeerRule {
                                                                    service,
                                                                    peer: peer_id,
                                                                    allowed: !is_allowed,
                                                                },
                                                            );
                                                        })
                                                        .child(
                                                            text(label)
                                                                .text_size(px(12.0))
                                                                .font_weight(
                                                                    if is_allowed || is_denied {
                                                                        FontWeight::MEDIUM
                                                                    } else {
                                                                        FontWeight::NORMAL
                                                                    },
                                                                )
                                                                .text_color(if is_allowed {
                                                                    p.accent
                                                                } else if is_denied {
                                                                    p.red_ink
                                                                } else {
                                                                    p.text_2
                                                                }),
                                                        )
                                                })
                                            },
                                        )),
                                )
                                .into_element()
                        }),
                    )
                    .child(serve_ports_manage_subrow(ui, service, serve_port_count, p))
                    .child(desktop_stream_host_mute_subrow(ui, service, p))
            },
        ))
        .into_element()
}

fn serve_ports_manage_subrow(
    ui: Ui,
    service: AclService,
    serve_port_count: Memo<usize>,
    p: UiPalette,
) -> Option<AnyElement> {
    if !matches!(service, AclService::TcpForward | AclService::UdpForward) {
        return None;
    }
    Some(
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .pt(px(8.0))
            .border_t_1()
            .border_t_color(p.border)
            .child(
                text(move || {
                    let count = serve_port_count.get();
                    format!("当前在「开发」页开放了 {count} 个本地端口")
                })
                .text_size(px(11.5))
                .text_color(p.text_3),
            )
            .child(action_button_xs(
                "管理开放端口 ›",
                ButtonVariant::Ghost,
                p,
                move || {
                    if !ui.dev_lens_enabled.get_untracked() {
                        ui.set_dev_lens_enabled(true);
                    }
                    ui.close_overlay();
                    ui.navigate(Route::Dev);
                },
            ))
            .into_element(),
    )
}

fn virtual_network_inbound_section(
    ui: Ui,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    let state = ui.state;
    let vn_summary = computed(move || {
        state.with(|s| {
            let local_vk = local_verifying_key(s);
            let Some(vn) = s.virtual_network.as_ref() else {
                return (false, false, false, false, None::<String>, None::<String>, 0usize, false, 0usize);
            };
            let local_rules = s
                .acl_view()
                .rules()
                .filter(|acl| Some(acl.provider) == local_vk);
            let acl_loaded = local_rules.is_some();
            let vip_rule_count = local_rules.map(|acl| acl.virtual_ip_rules.len()).unwrap_or(0);
            let local_site_count = vn
                .routes
                .iter()
                .filter(|route| {
                    route.offers.iter().any(|o| {
                        Some(o.provider) == local_vk
                            && matches!(
                                o.approval,
                                SubnetOfferApproval::Approved | SubnetOfferApproval::Pending
                            )
                    })
                })
                .count();
            let vip_label = vn.local_ipv4.clone().or_else(|| vn.local_ipv6.clone());
            (
                true,
                vn.supported,
                vn.enabled,
                vn.can_manage_local,
                vip_label,
                vn.unsupported_reason.clone(),
                vip_rule_count,
                acl_loaded,
                local_site_count,
            )
        })
    });
    let vn_enabled = computed(move || vn_summary.with(|t| t.2));
    let can_save_local_acl = computed(move || state.with(|s| s.acl_view().can_save(None).is_ok()));

    let row_vn_switch = apple_list_row(p, false)
        .child(
            view()
                .flex_row()
                .flex_1()
                .min_w(px(0.0))
                .items_center()
                .gap(px(10.0))
                .child(
                    view()
                        .size(px(28.0))
                        .flex_shrink_0()
                        .rounded(px(8.0))
                        .bg(p.bg_subtle)
                        .items_center()
                        .justify_center()
                        .child(icon_view(UiIcon::Server, 15.0, p.text_2)),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("虚拟私网总开关与本机 VIP", p))
                        .child(
                            text(move || {
                                vn_summary.with(
                                    |(
                                        loaded,
                                        supported,
                                        enabled,
                                        _,
                                        vip,
                                        unsupported_reason,
                                        _,
                                        _,
                                        _,
                                    )| {
                                        if !*loaded {
                                            "等待宿主同步虚拟私网状态…".to_owned()
                                        } else if !*supported {
                                            unsupported_reason
                                                .clone()
                                                .unwrap_or_else(|| "当前宿主不支持虚拟私网".to_owned())
                                        } else if !*enabled {
                                            "未启用虚拟网卡".to_owned()
                                        } else if let Some(addr) = vip {
                                            format!("已启用 · 本机 VIP：{addr}")
                                        } else {
                                            "已启用 · 正在分配本机虚拟 IP".to_owned()
                                        }
                                    },
                                )
                            })
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                        ),
                ),
        )
        .child(dynamic(move || {
            let (loaded, supported, enabled, can_manage_local, ..) = vn_summary.get();
            let disabled = !live.get() || !loaded || !supported || !can_manage_local;
            ios_switch(
                Some(SharedString::from("虚拟私网总开关")),
                move || enabled,
                disabled,
                true,
                move |next| ui.send(Action::SetVirtualNetworkEnabled(next)),
                p,
            )
        }));

    let row_vip_presets = when(vn_enabled, move || {
        view()
            .flex_col()
            .gap(px(8.0))
            .px(px(14.0))
            .py(px(12.0))
            .border_t_1()
            .border_t_color(p.border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(row_title("本机 VIP 快捷入站档位", p))
                    .child(dynamic(move || {
                        let (_, _, _, _, _, _, rule_cnt, acl_loaded, _) = vn_summary.get();
                        if !acl_loaded {
                            badge("同步中", Tone::Neutral, p)
                        } else if rule_cnt == 0 {
                            badge("严格隔离", Tone::Blue, p)
                        } else {
                            badge(format!("{rule_cnt} 条入站规则"), Tone::Green, p)
                        }
                    })),
            )
            .child(
                text(move || {
                    vn_summary.with(|(_, _, _, _, _, _, rule_cnt, acl_loaded, site_cnt)| {
                        if !*acl_loaded {
                            "正在同步本机私网访问规则…".to_owned()
                        } else if *rule_cnt == 0 && *site_cnt == 0 {
                            "严格隔离（0 条入站规则）".to_owned()
                        } else if *rule_cnt == 0 {
                            format!("严格隔离（0 条入站规则 · 发布 {site_cnt} 个局域网出口）")
                        } else if *site_cnt == 0 {
                            format!("自定义（已配置 {rule_cnt} 条入站规则）")
                        } else {
                            format!(
                                "自定义（已配置 {rule_cnt} 条入站规则 · 发布 {site_cnt} 个局域网出口）"
                            )
                        }
                    })
                })
                .text_size(px(12.0))
                .text_color(p.text_2),
            )
            .child(dynamic(move || {
                let can_edit = can_save_local_acl.get();
                let has_peers = !peers.with(Vec::is_empty);
                let rule_cnt = vn_summary.with(|t| t.6);
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        action_button_xs(
                            "严格隔离（清空入站）",
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                let rules = state.with_untracked(|s| {
                                    let local_vk = local_verifying_key(s);
                                    s.acl_view()
                                        .rules()
                                        .filter(|acl| Some(acl.provider) == local_vk)
                                        .map(|acl| acl.virtual_ip_rules.clone())
                                        .unwrap_or_default()
                                });
                                for rule in rules {
                                    ui.send(Action::SetVirtualIpRule {
                                        provider: None,
                                        peers: vec![rule.peer],
                                        selector: rule.selector,
                                        effect: None,
                                    });
                                }
                                ui.show_toast("已清空本机 VIP 入站规则，恢复严格隔离".to_owned());
                            },
                        )
                        .disabled(!can_edit || rule_cnt == 0),
                    )
                    .child(
                        action_button_xs(
                            "允许成员 Ping + SSH",
                            ButtonVariant::Soft,
                            p,
                            move || {
                                let target_peers: Vec<VerifyingKeyId> = peers.with_untracked(|ps| {
                                    ps.iter()
                                        .map(|peer| VerifyingKeyId::from_bytes(*peer.id.as_bytes()))
                                        .collect()
                                });
                                if !target_peers.is_empty() {
                                    ui.send(Action::SetVirtualIpRule {
                                        provider: None,
                                        peers: target_peers.clone(),
                                        selector: VirtualNetworkSelectorDto {
                                            proto: Some(VirtualNetworkProto::Icmp),
                                            port_start: None,
                                            port_end: None,
                                        },
                                        effect: Some(VirtualNetworkRuleEffect::Allow),
                                    });
                                    ui.send(Action::SetVirtualIpRule {
                                        provider: None,
                                        peers: target_peers,
                                        selector: VirtualNetworkSelectorDto {
                                            proto: Some(VirtualNetworkProto::Tcp),
                                            port_start: Some(22),
                                            port_end: Some(22),
                                        },
                                        effect: Some(VirtualNetworkRuleEffect::Allow),
                                    });
                                    ui.show_toast(
                                        "已放行所有成员 Ping 与 SSH (:22) 访问本机 VIP".to_owned(),
                                    );
                                }
                            },
                        )
                        .disabled(!can_edit || !has_peers),
                    )
                    .child(
                        action_button_xs(
                            "允许成员全端口访问",
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                let target_peers: Vec<VerifyingKeyId> = peers.with_untracked(|ps| {
                                    ps.iter()
                                        .map(|peer| VerifyingKeyId::from_bytes(*peer.id.as_bytes()))
                                        .collect()
                                });
                                if !target_peers.is_empty() {
                                    ui.send(Action::SetVirtualIpRule {
                                        provider: None,
                                        peers: target_peers,
                                        selector: VirtualNetworkSelectorDto {
                                            proto: None,
                                            port_start: None,
                                            port_end: None,
                                        },
                                        effect: Some(VirtualNetworkRuleEffect::Allow),
                                    });
                                    ui.show_toast(
                                        "已放行所有成员访问本机全部私网端口".to_owned(),
                                    );
                                }
                            },
                        )
                        .disabled(!can_edit || !has_peers),
                    )
            }))
    });

    let row_jump_mesh_rules = nav_row(
        "细化私网端口与局域网规则",
        Some("前往「私网」管理自定义端口、单设备放行与局域网出口规则"),
        || "私网规则抽屉".to_owned(),
        true,
        move || ui.jump_to_mesh_rules(None),
        p,
    );

    view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("虚拟私网入站（本机 VIP 与局域网出口）", p))
        .child(
            apple_group_card(p)
                .child(row_vn_switch)
                .child(row_vip_presets)
                .child(row_jump_mesh_rules),
        )
        .into_element()
}

fn desktop_stream_host_mute_subrow(ui: Ui, service: AclService, p: UiPalette) -> Option<AnyElement> {
    if service != AclService::DesktopStream {
        return None;
    }
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let mute_enabled = computed(move || ui.state.with(|s| s.desktop_stream.host_mute_enabled()));
        Some(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .pt(px(8.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text("别人看我桌面时自动静音本机扬声器")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("仅将声音发给观看方，避免本机外放干扰。")
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                        ),
                )
                .child(ios_switch(
                    Some(SharedString::from("别人看我桌面时自动静音本机扬声器")),
                    move || mute_enabled.get(),
                    false,
                    false,
                    move |enabled| {
                        ui.send(Action::DesktopStream(
                            crate::desktop_stream::Action::UpdatePrefs(
                                miocube_types::desktop_stream::ViewerPrefsPatch::HostMuteEnabled(
                                    enabled,
                                ),
                            ),
                        ));
                    },
                    p,
                ))
                .into_element(),
        )
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        let _ = (ui, p);
        None
    }
}

fn local_service_meta(service: AclService) -> (UiIcon, &'static str, &'static str) {
    match service {
        AclService::DesktopStream => (
            UiIcon::Monitor,
            "桌面串流",
            "开启即默认放行同网正式成员观看本机画面与音频，可对单设备单独禁止",
        ),
        AclService::DesktopInput => (
            UiIcon::CrossScreen,
            "跨屏键鼠",
            "开启即默认放行同网正式成员无缝移入键鼠控制，可对单设备单独禁止",
        ),
        AclService::Clipboard => (
            UiIcon::Clipboard,
            "剪贴板同步",
            "开启即默认与同网正式成员同步文本与图片剪贴板，可对单设备单独禁止",
        ),
        AclService::Files => (
            UiIcon::File,
            "文件接收",
            "开启即默认接收同网正式成员发送的文件，可对单设备单独禁止",
        ),
        AclService::Notifications => (
            UiIcon::Mobile,
            "通知同步",
            "开启即默认与同网正式成员同步本机通知，可对单设备单独禁止",
        ),
        AclService::TcpForward => (UiIcon::Link, "TCP 端口转发", "向授权设备开放白名单中的 TCP 端口"),
        AclService::UdpForward => (UiIcon::Link, "UDP 端口转发", "向授权设备开放白名单中的 UDP 端口"),
        AclService::Terminal => (UiIcon::Terminal, "远程终端", "允许授权设备打开本机命令行"),
        AclService::Web => (UiIcon::Server, "本地 Web 服务", "允许授权设备访问本机开放的网页服务"),
    }
}

// ---------------------------------------------------------------------------
// Subpage 3: Relay (global transport note + readonly status + real toggle)
// ---------------------------------------------------------------------------

fn relay_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let netcheck_card = dynamic(move || {
        state.with(|s| match &s.netcheck {
            NetcheckState::Idle => view()
                .flex_col()
                .gap(px(6.0))
                .child(row_title("智能优选公共中继", p))
                .child(
                    text("尚未执行本机网络体检，暂未测得就近中继延迟。")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                ),
            NetcheckState::Running => view()
                .flex_col()
                .gap(px(6.0))
                .child(row_title("智能优选公共中继", p))
                .child(
                    text("正在探测就近中继节点…")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                ),
            NetcheckState::Failed(err) => view()
                .flex_col()
                .gap(px(6.0))
                .child(row_title("智能优选公共中继", p))
                .child(inline_note(
                    format!("最近一次中继探测失败：{}", crate::sanitize_diagnostic_text(err)),
                    Tone::Amber,
                    p,
                )),
            NetcheckState::Ready(report) => {
                let mut rows = view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(row_title("当前中继运行状态", p))
                            .child(badge(netcheck_summary_badge(report), netcheck_summary_tone(report), p)),
                    );
                if report.relays.is_empty() {
                    rows = rows.child(
                        text("暂未观测到可用中继节点。")
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    );
                } else {
                    let mut relays: Vec<_> = report.relays.iter().collect();
                    relays.sort_by_key(|r| (r.probe.rtt_ms().is_none(), r.probe.rtt_ms()));
                    for (idx, relay) in relays.into_iter().take(4).enumerate() {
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
                        rows = rows.child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(text(label).text_size(px(12.5)).text_color(p.text_1))
                                .child(badge(metric, tone, p)),
                        );
                    }
                }
                rows
            }
        })
    });

    let member_relay_card = member_relay_toggle_card(ui, p);

    view()
        .flex_col()
        .gap(px(14.0))
        .child(inline_note(
            "MioCube 始终优先建立局域网或公网 P2P 直连；仅当双方 NAT 严格受限时自动回落中继。所有数据全程端到端加密，中继节点无法解密任何内容。",
            Tone::Blue,
            p,
        ))
        .child(
            apple_group_card(p)
                .child(view().p(px(14.0)).child(netcheck_card))
                .child(
                    apple_list_row(p, true)
                        .child(
                            text("默认自动就近选择中继节点，无需手动配置。")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                                .flex_1(),
                        )
                        .child(action_button_xs(
                            "连接体检 ›",
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                ui.overlay.set(Some(Overlay::Diag));
                                ui.send(Action::RunNetcheck);
                            },
                        )),
                ),
        )
        .child(member_relay_card)
        .into_element()
}

fn member_relay_toggle_card(ui: Ui, p: UiPalette) -> AnyElement {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        // `links::Snapshot::diagnostic` derives the tail segment directly from
        // `MemberLinksDto.member_data_relay_available` & `member_data_relay_enabled`.
        let status = computed(move || {
            ui.state.with(|s| {
                let line = s.links.diagnostic(&s.devices).link_line;
                match line.rsplit_once(" · ").map(|(_, tail)| tail) {
                    Some("中继开") => Some(Some(true)),
                    Some("中继关") => Some(Some(false)),
                    Some("中继禁用") => Some(None),
                    _ => None,
                }
            })
        });
        apple_group_card(p)
            .child(
                apple_list_row(p, false)
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(row_title("允许本机临时协助转发", p))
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
                    )
                    .child(dynamic(move || match status.get() {
                        Some(Some(enabled)) => ios_switch(
                            Some(SharedString::from("允许本机临时协助转发")),
                            move || enabled,
                            false,
                            false,
                            move |next| ui.send(Action::MemberDataRelayEnabled(next)),
                            p,
                        ),
                        _ => ios_switch(
                            Some(SharedString::from("允许本机临时协助转发")),
                            || false,
                            true,
                            false,
                            |_| (),
                            p,
                        ),
                    })),
            )
            .into_element()
    }

    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        let _ = ui;
        apple_group_card(p)
            .child(
                apple_list_row(p, false).child(
                    view()
                        .flex_col()
                        .flex_1()
                        .gap(px(2.0))
                        .child(row_title("允许本机临时协助转发", p))
                        .child(
                            text("当前宿主未开放成员数据中继控制。")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                ),
            )
            .into_element()
    }
}

// ---------------------------------------------------------------------------
// Subpage 4: Backup (Encrypted backup + Recovery export + Segmented verify +
//            Honest CLI note + In-place Leave network confirmation)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyCardMode {
    EncryptedFile,
    PaperCard,
}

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
    let send_leave = send.clone();

    // Card 1: Encrypted Backup, Genesis Recovery Card Export, Segmented Verification
    let card_backup = apple_group_card(p)
        // Row 1: Encrypted backup export
        .child(
            view()
                .flex_col()
                .child(
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("加密备份包", p))
                                .child(
                                    text("使用口令加密导出本机身份与网络状态，用于重装或迁移备份。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                )
                                .child(dynamic(move || backup_status_note(&backup_state.get(), p))),
                        )
                        .child(dynamic(move || {
                            let running = secret_job_running(state);
                            action_button_xs(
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
                        view()
                            .px(px(14.0))
                            .pb(px(14.0))
                            .child(encrypted_backup_form(
                                state,
                                send_backup.clone(),
                                move || backup_open.set(false),
                                p,
                            ))
                    },
                )),
        )
        // Row 2: Genesis custody & offline recovery card export
        .child(
            view()
                .flex_col()
                .child(
                    apple_list_row(p, true)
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
                                        .child(row_title("创世凭证与离线恢复卡", p))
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
                        )
                        .child(when(holds_genesis, move || {
                            dynamic(move || {
                                action_button_xs(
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
                                        recovery_export_open
                                            .set(!recovery_export_open.get_untracked())
                                    },
                                )
                            })
                        })),
                )
                .child(when(
                    move || holds_genesis.get() && recovery_export_open.get(),
                    move || {
                        let dispatch = send_recovery.clone();
                        view().px(px(14.0)).pb(px(14.0)).child(recovery_save_view(
                            state,
                            move |action| dispatch(action),
                            false,
                            p,
                        ))
                    },
                )),
        )
        // Row 3: Offline recovery card verification (Encrypted File | Paper Card segmented)
        .child(
            view()
                .flex_col()
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(row_title("校验离线恢复卡", p))
                                .child(
                                    text("支持校验加密恢复文件或纸质恢复卡，仅离线核对不改变当前身份。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                )
                                .child(verification_result_view(state, p)),
                        )
                        .child(dynamic(move || {
                            let running = secret_job_running(state);
                            action_button_xs(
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
                        view()
                            .px(px(14.0))
                            .pb(px(14.0))
                            .child(segmented_verify_form(
                                state,
                                send_verify.clone(),
                                move || verify_open.set(false),
                                p,
                            ))
                    },
                )),
        );

    // Card 2: Honest read-only CLI guidance for Replacement / Import / Rotation
    let card_cli_ops = apple_group_card(p).child(
        view()
            .flex_col()
            .gap(px(6.0))
            .p(px(14.0))
            .child(row_title("换新设备迁移、备份导入与密钥轮换", p))
            .child(
                text("当前桌面界面尚未开放备份导入、换机身份迁移与网络密钥轮换操作。如需执行这些管理操作，请在对应节点使用 miocube 命令行工具（CLI）。")
                    .text_size(px(12.0))
                    .text_color(p.text_2),
            )
            .child(dynamic(move || {
                local_device.get().map(|d| {
                    text(format!("本机节点 ID：{}", grouped_node_id(&d.id)))
                        .font_family("Consolas, monospace")
                        .text_size(px(11.0))
                        .text_color(p.text_3)
                })
            })),
    );

    // Card 3: Centered red "退出当前网络…" with in-place warning confirmation
    let card_leave = when(
        move || local_device.with(Option::is_some),
        move || {
            let can_leave = computed(move || {
                local_device.with(|d| {
                    d.as_ref()
                        .is_some_and(|d| !d.administrator || holds_genesis.get())
                })
            });
            let send_leave = send_leave.clone();
            apple_group_card(p)
                .border_color(p.red_border)
                .child(dynamic(move || {
                    let send_leave = send_leave.clone();
                    if !leave_confirm_open.get() {
                        view()
                            .flex_col()
                            .items_center()
                            .gap(px(6.0))
                            .p(px(12.0))
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("退出当前网络")))
                                    .w_full()
                                    .py(px(8.0))
                                    .rounded(px(10.0))
                                    .items_center()
                                    .justify_center()
                                    .bg(Color::TRANSPARENT)
                                    .hover(|s| s.bg(p.red_soft))
                                    .disabled(!can_leave.get())
                                    .on_press(move || leave_confirm_open.set(true))
                                    .child(
                                        text("退出当前网络…")
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if can_leave.get() {
                                                p.red
                                            } else {
                                                p.text_3
                                            }),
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
                            .gap(px(10.0))
                            .p(px(14.0))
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
                                            let target = state.with_untracked(|s| {
                                                s.devices.iter().find(|d| d.own).and_then(|d| {
                                                    let ok = !d.administrator || s.holds_genesis;
                                                    ok.then(|| d.id.clone())
                                                })
                                            });
                                            leave_confirm_open.set(false);
                                            if let Some(id) = target {
                                                send_leave(Action::Manage(id, DeviceAction::Leave));
                                                ui.close_overlay();
                                            }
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
        .gap(px(12.0))
        .child(card_backup)
        .child(card_cli_ops)
        .child(card_leave)
        .into_element()
}

fn encrypted_backup_form(
    state: Signal<Snapshot>,
    send: Rc<dyn Fn(Action)>,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> AnyElement {
    let passphrase = secret_signal();
    let confirm = secret_signal();
    let path = signal(String::new());
    let picker_error = signal(false);

    view()
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(p.bg_canvas)
        .child(password_pair_box(passphrase, confirm, p))
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(
                    text("保存路径")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                )
                .child(
                    style_input(input(), p)
                        .label("保存路径")
                        .placeholder("选择保存位置或输入文件路径")
                        .value(move || path.get())
                        .on_change(move |v: &str| path.set(v.to_owned())),
                )
                .child(
                    action_button_xs("选择保存位置…", ButtonVariant::Secondary, p, move || {
                        spawn(async move {
                            let dialog = SaveDialog::new()
                                .title("导出加密备份包")
                                .file_name("MioCube-加密备份.json");
                            match pick_save_path(dialog).await {
                                Ok(Some(chosen)) => {
                                    let _ = path.try_set(chosen.to_string_lossy().into_owned());
                                    let _ = picker_error.try_set(false);
                                }
                                Ok(None) => (),
                                Err(_) => {
                                    let _ = picker_error.try_set(true);
                                }
                            }
                        });
                    })
                    .self_start(),
                ),
        )
        .child(when(
            move || picker_error.get(),
            move || inline_note("无法打开保存窗口，请手动输入文件路径。", Tone::Red, p),
        ))
        .child(
            button_row()
                .child(dynamic(move || {
                    let enabled = !path.with(|s| s.trim().is_empty())
                        && secret_pair_matches(passphrase, confirm)
                        && !secret_job_running(state);
                    let send = send.clone();
                    action_button(
                        "导出加密备份",
                        ButtonVariant::Primary,
                        enabled,
                        move || {
                            let target = PathBuf::from(path.get_untracked().trim());
                            let secret = take_secret(passphrase);
                            confirm.set(LocalApiSecret::default());
                            send(Action::ExportEncryptedBackup {
                                path: target,
                                passphrase: secret,
                            });
                            close();
                        },
                        p,
                    )
                }))
                .child(action_button_sm("取消", ButtonVariant::Ghost, p, close)),
        )
        .into_element()
}

fn segmented_verify_form(
    state: Signal<Snapshot>,
    send: Rc<dyn Fn(Action)>,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> AnyElement {
    let mode = signal(VerifyCardMode::EncryptedFile);
    let selected_file = signal(None::<PathBuf>);
    let pasted_card = secret_signal();
    let passphrase = secret_signal();
    let picker_error = signal(false);

    view()
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(p.bg_canvas)
        .child(dynamic(move || {
            apple_seg_bar(p)
                .child(apple_seg_item(
                    "加密恢复文件",
                    mode.get() == VerifyCardMode::EncryptedFile,
                    move || mode.set(VerifyCardMode::EncryptedFile),
                    p,
                ))
                .child(apple_seg_item(
                    "纸质恢复卡",
                    mode.get() == VerifyCardMode::PaperCard,
                    move || {
                        passphrase.set(LocalApiSecret::default());
                        mode.set(VerifyCardMode::PaperCard);
                    },
                    p,
                ))
        }))
        .child(
            text(move || match mode.get() {
                VerifyCardMode::EncryptedFile => {
                    "选择或粘贴加密恢复卡内容，并输入导出时设置的口令。"
                }
                VerifyCardMode::PaperCard => "选择或粘贴纸质恢复卡完整文本，无需口令。",
            })
            .text_size(px(12.0))
            .text_color(p.text_2),
        )
        .child(
            when(
                move || selected_file.with(Option::is_some),
                move || {
                    button_row()
                        .child(dynamic(move || {
                            selected_file.with(|path| {
                                let path = path.as_ref()?;
                                let name = path.file_name().unwrap_or(path.as_os_str());
                                Some(badge(
                                    format!("已选文件：{}", name.to_string_lossy()),
                                    Tone::Neutral,
                                    p,
                                ))
                            })
                        }))
                        .child(action_button_xs("清除文件", ButtonVariant::Ghost, p, move || {
                            selected_file.set(None);
                        }))
                },
            )
            .otherwise(move || secret_input_field("恢复卡文本内容", pasted_card, p)),
        )
        .child(
            action_button_xs("选择恢复卡文件…", ButtonVariant::Secondary, p, move || {
                spawn(async move {
                    let dialog =
                        OpenDialog::files().filter(FileFilter::new("恢复卡", ["txt", "json"]));
                    match pick_paths(dialog).await {
                        Ok(Some(paths)) => {
                            if let Some(path) = paths.into_iter().next()
                                && selected_file.try_set(Some(path))
                            {
                                pasted_card.set(LocalApiSecret::default());
                                let _ = picker_error.try_set(false);
                            }
                        }
                        Ok(None) => (),
                        Err(_) => {
                            let _ = picker_error.try_set(true);
                        }
                    }
                });
            })
            .self_start(),
        )
        .child(when(
            move || picker_error.get(),
            move || inline_note("无法打开文件选择窗口。", Tone::Red, p),
        ))
        .child(when(
            move || mode.get() == VerifyCardMode::EncryptedFile,
            move || secret_input_field("加密恢复卡口令", passphrase, p),
        ))
        .child(
            button_row()
                .child(dynamic(move || {
                    let has_source = selected_file.with(Option::is_some)
                        || pasted_card.with(|c| !c.trim().is_empty());
                    let pass_ok = match mode.get() {
                        VerifyCardMode::PaperCard => true,
                        VerifyCardMode::EncryptedFile => passphrase.with(|s| !s.is_empty()),
                    };
                    let enabled = has_source && pass_ok && !secret_job_running(state);
                    let send = send.clone();
                    action_button(
                        "开始校验",
                        ButtonVariant::Primary,
                        enabled,
                        move || {
                            let source = match selected_file.get_untracked() {
                                Some(path) => RecoveryCardSource::File(path),
                                None => RecoveryCardSource::Pasted(take_secret(pasted_card)),
                            };
                            let pass = match mode.get_untracked() {
                                VerifyCardMode::PaperCard => {
                                    passphrase.set(LocalApiSecret::default());
                                    None
                                }
                                VerifyCardMode::EncryptedFile => {
                                    let secret = take_secret(passphrase);
                                    (!secret.is_empty()).then_some(secret)
                                }
                            };
                            send(Action::VerifyRecoveryCard {
                                source,
                                passphrase: pass,
                            });
                            close();
                        },
                        p,
                    )
                }))
                .child(action_button_sm("取消", ButtonVariant::Ghost, p, close)),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 5: Advanced (Intro text + 3 switches + Network Relay entry)
// ---------------------------------------------------------------------------

fn advanced_page(ui: Ui, p: UiPalette) -> AnyElement {
    let relay_summary_text = computed(move || {
        ui.state.with(|s| match &s.netcheck {
            NetcheckState::Ready(report) => preferred_relay_brief(report),
            _ => relay_state_brief(s),
        })
    });

    view()
        .flex_col()
        .gap(px(14.0))
        .child(
            text("这些选项面向远程开发与网络排障场景。开启后将在顶栏显示对应工作区透镜，或于窗口底部展示实时诊断状态条。")
                .text_size(px(12.5))
                .text_color(p.text_2),
        )
        .child(
            apple_group_card(p)
                // Switch 1: Remote Dev (blue)
                .child(
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("远程开发", p))
                                .child(
                                    text("在顶栏启用「开发」透镜，管理远程终端、端口转发与本机开放端口。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(ios_switch(
                            Some(SharedString::from("远程开发")),
                            move || ui.dev_lens_enabled.get(),
                            false,
                            true,
                            move |next| ui.set_dev_lens_enabled(next),
                            p,
                        )),
                )
                // Switch 2: Virtual Private Network / Mesh (blue)
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("虚拟私网", p))
                                .child(
                                    text("在顶栏启用「私网」透镜，管理私网设备、远端局域网与访问规则。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(ios_switch(
                            Some(SharedString::from("虚拟私网")),
                            move || ui.mesh_lens_enabled.get(),
                            false,
                            true,
                            move |next| ui.set_mesh_lens_enabled(next),
                            p,
                        )),
                )
                // Switch 3: Developer live diagnostics strip (green)
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("开发者实时诊断条", p))
                                .child(
                                    text("在窗口底部显示单行连接状态条（服务状态、直连设备数、RTT、虚拟私网）。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(ios_switch(
                            Some(SharedString::from("开发者实时诊断条")),
                            move || ui.developer_debug.get(),
                            false,
                            false,
                            move |next| ui.set_developer_debug(next),
                            p,
                        )),
                ),
        )
        .child(apple_group_card(p).child(nav_row(
            "网络中继",
            Some("直连受限时自动回落中继与成员协助转发"),
            move || relay_summary_text.get(),
            false,
            move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Relay))),
            p,
        )))
        .into_element()
}

// ---------------------------------------------------------------------------
// Shared private helpers
// ---------------------------------------------------------------------------

fn row_title(label: &'static str, p: UiPalette) -> Text {
    text(label)
        .text_size(px(13.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.text_1)
}

fn style_input(input: nsh_base::Input, p: UiPalette) -> nsh_base::Input {
    input
        .w_full()
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.bg_card)
        .text_color(p.text_1)
        .focus(|s| s.border_color(p.accent))
}

fn secret_signal() -> Signal<LocalApiSecret> {
    signal_with(LocalApiSecret::default(), SignalEquals::Never)
}

fn take_secret(secret: Signal<LocalApiSecret>) -> LocalApiSecret {
    let mut value = LocalApiSecret::default();
    secret.update(|source| std::mem::swap(&mut value, source));
    value
}

fn secret_pair_matches(first: Signal<LocalApiSecret>, second: Signal<LocalApiSecret>) -> bool {
    first.with(|value| {
        value.encode_utf16().count() >= 8 && second.with(|again| value.as_str() == again.as_str())
    })
}

fn secret_job_running(state: Signal<Snapshot>) -> bool {
    state.with(|s| s.recovery_verification_running || s.backup_export == BackupExportState::Saving)
}

fn secret_input_field(label: &'static str, value: Signal<LocalApiSecret>, p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(5.0))
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_2),
        )
        .child(
            style_input(input(), p)
                .label(label)
                .masked(true)
                .value(move || value.with(|v| v.as_str().to_owned()))
                .on_change(move |text: &str| value.set(text.to_owned().into())),
        )
}

fn password_pair_box(
    passphrase: Signal<LocalApiSecret>,
    confirm: Signal<LocalApiSecret>,
    p: UiPalette,
) -> View {
    let strength = computed(move || {
        passphrase
            .with(|value| (!value.is_empty()).then(|| password_strength_score(value.as_str())))
    });
    let mismatch = computed(move || {
        confirm.with(|again| {
            !again.is_empty() && passphrase.with(|value| value.as_str() != again.as_str())
        })
    });
    view()
        .flex_col()
        .gap(px(8.0))
        .child(secret_input_field("设置加密口令（至少 8 位）", passphrase, p))
        .child(dynamic(move || {
            strength.get().map(|(score, tone)| {
                let (label, fill) = match tone {
                    Tone::Green => ("强", ProgressTone::Done),
                    Tone::Amber => ("中", ProgressTone::Paused),
                    _ => ("弱", ProgressTone::Interrupted),
                };
                view()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        text(format!("口令强度：{label}"))
                            .text_size(px(11.5))
                            .text_color(p.text_2),
                    )
                    .child(progress_bar(f32::from(score) / 100.0, fill, p))
            })
        }))
        .child(secret_input_field("再次确认口令", confirm, p))
        .child(when(
            move || mismatch.get(),
            move || inline_note("两次输入的口令不一致。", Tone::Amber, p),
        ))
}

fn backup_status_note(state: &BackupExportState, p: UiPalette) -> Option<View> {
    Some(match state {
        BackupExportState::Idle => return None,
        BackupExportState::Saving => inline_note("正在生成并写入加密备份包…", Tone::Blue, p),
        BackupExportState::Saved => inline_note("加密备份包已保存。", Tone::Green, p),
        BackupExportState::Failed(msg) => inline_note(
            format!("导出失败：{}", crate::sanitize_diagnostic_text(msg)),
            Tone::Red,
            p,
        ),
    })
}

fn verification_result_view(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
    let status = computed(move || {
        state.with(|s| {
            (
                s.recovery_verification_running,
                s.recovery_verification.clone(),
            )
        })
    });
    dynamic(move || {
        let (running, result) = status.get();
        if running {
            Some(inline_note("正在离线校验恢复卡…", Tone::Blue, p))
        } else {
            result.as_ref().map(|r| verification_outcome_note(r, p))
        }
    })
}

fn verification_outcome_note(result: &VerifyRecoveryOutcome, p: UiPalette) -> View {
    if result.ok {
        let detail = result.network_id.map_or_else(
            || "恢复卡校验通过。".to_owned(),
            |id| format!("校验通过 · 网络 ID：{} / {}", id.root, id.genesis),
        );
        return inline_note(detail, Tone::Green, p);
    }
    let message = match result.message.as_str() {
        "invalid recovery card or passphrase" => "恢复卡或口令不正确，请核对后重试。",
        "could not read the selected recovery card" => "无法读取所选恢复卡，请重新选择文件。",
        "recovery card input is too large" => "恢复卡内容过长，请检查文件或粘贴内容。",
        "invalid recovery card text" => "恢复卡不是有效的文本文件。",
        "后台服务控制连接尚未就绪。" => "后台服务尚未连接，请稍后重试。",
        _ => "恢复卡校验失败，请检查文件与口令后重试。",
    };
    inline_note(message, Tone::Red, p)
}

fn netcheck_summary_badge(report: &NetcheckReport) -> &'static str {
    match report.summary_code {
        LocalApiNetcheckSummary::DirectReady => "直连就绪",
        LocalApiNetcheckSummary::SymmetricNatRelayFallback => "对称 NAT · 中继兜底",
        LocalApiNetcheckSummary::RelayOnly => "仅中继",
        LocalApiNetcheckSummary::UdpRestricted => "UDP 受限",
        LocalApiNetcheckSummary::Offline => "外网不可达",
    }
}

fn netcheck_summary_tone(report: &NetcheckReport) -> Tone {
    match report.summary_code {
        LocalApiNetcheckSummary::DirectReady => Tone::Green,
        LocalApiNetcheckSummary::SymmetricNatRelayFallback
        | LocalApiNetcheckSummary::RelayOnly
        | LocalApiNetcheckSummary::UdpRestricted => Tone::Amber,
        LocalApiNetcheckSummary::Offline => Tone::Red,
    }
}

fn preferred_relay_brief(report: &NetcheckReport) -> String {
    let mut best: Option<(usize, bool, &str, u64)> = None;
    for (idx, relay) in report.relays.iter().enumerate() {
        if let RelayProbeOutcome::Reachable { rtt_ms } = relay.probe {
            let better = match best {
                None => true,
                Some((_, prev_pref, _, prev_rtt)) => {
                    (relay.preferred && !prev_pref)
                        || (relay.preferred == prev_pref && rtt_ms < prev_rtt)
                }
            };
            if better {
                best = Some((idx, relay.preferred, relay.name.as_str(), rtt_ms));
            }
        }
    }
    if let Some((idx, _, name, rtt_ms)) = best {
        format!("{} · {rtt_ms}ms", sanitize_relay_name(name, idx))
    } else {
        "自动优选".to_owned()
    }
}

fn sanitize_relay_name(raw: &str, idx: usize) -> String {
    let clean = crate::sanitize_diagnostic_text(raw);
    if !clean.is_empty()
        && clean.parse::<std::net::IpAddr>().is_err()
        && clean
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
    {
        clean
    } else {
        format!("中继 {}", idx + 1)
    }
}

fn relay_state_brief(state: &Snapshot) -> String {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        let line = state.links.diagnostic(&state.devices).link_line;
        match line.rsplit_once(" · ").map(|(_, tail)| tail) {
            Some("中继开") => "自动优选 · 协助转发开".to_owned(),
            Some("中继关") => "自动优选".to_owned(),
            Some("中继禁用") => "成员中继禁用".to_owned(),
            _ => "自动优选".to_owned(),
        }
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = state;
        "自动优选".to_owned()
    }
}

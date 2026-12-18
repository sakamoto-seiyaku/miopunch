//! Scheme E2 Daily Lens (Frozen Scheme C Continuity Deck + E2 pro affordances):
//! - Conditional priority bar (pending join approval / inbound file offer)
//! - 3 Apple Control Center Continuity tiles: Shared Mouse/Keyboard, Universal Clipboard, Cross-Device Notifications
//! - Apple Home Hardware Gallery of remote devices (no local machine disguised as peer)
//!   with 1-click direct Parsec desktop stream, drag-and-drop file send, subtle Dev/Mesh pro affordances.

use miocube_types::{NodeId, host_ipc::AclService};
use nsh_base::input;
#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
use nsh_core::element::FileDropEvent;
use nsh_core::{
    element::{AnyElement, dynamic, each, set_clipboard, when},
    prelude::*,
};

use crate::{
    Overlay, Route, Ui,
    cross_v3::CrossTab,
    devices_v3::{DeviceDetailTab, InboundFileOffer},
    node::{Action, Device, PendingRequest, Snapshot},
    terminal_launch::{self, LaunchOutcome},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button_sm, apple_tile, badge, empty_state,
        lens_section_head, row_item, row_list,
    },
};

#[derive(Clone, PartialEq)]
struct RemoteDeviceCard {
    device: Device,
    connected: bool,
    path_label: String,
    mesh_ip: Option<String>,
    can_terminal: bool,
    can_stream: bool,
}

fn device_label(device: &Device) -> String {
    device
        .display_name
        .clone()
        .unwrap_or_else(|| crate::short_id(&device.id).to_owned())
}

fn peer_can_service(snapshot: &Snapshot, device: &Device, service: AclService) -> bool {
    let Ok(node_id) = device.id.parse::<NodeId>() else {
        return true;
    };
    let Some(remote) = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.remote_acl.as_ref())
    else {
        return true;
    };
    let Some(row) = remote
        .services
        .iter()
        .find(|s| s.provider == node_id && s.service == service)
    else {
        return true;
    };
    row.supported != Some(false) && row.enabled != Some(false) && row.allowed
}

pub(crate) fn render(ui: Ui, p: UiPalette) -> AnyElement {
    let clip_opts_open = signal(false);

    let remote_devices = computed(move || {
        ui.state.with(|snapshot| {
            let query = ui
                .devices_home
                .search
                .with(|q| q.trim().to_lowercase());
            snapshot
                .devices
                .iter()
                .filter(|d| !d.own)
                .filter(|d| {
                    query.is_empty()
                        || d.id.to_lowercase().contains(&query)
                        || d.display_name
                            .as_deref()
                            .is_some_and(|n| n.to_lowercase().contains(&query))
                })
                .map(|device| {
                    let (path_label, connected, _) =
                        crate::devices_v3::device_connection(snapshot, device);
                    let mesh_ip = crate::devices_v3::device_virtual_addresses(snapshot, device)
                        .and_then(|a| a.ipv4.or(a.ipv6));
                    let can_terminal = peer_can_service(snapshot, device, AclService::Terminal);
                    let can_stream = peer_can_service(snapshot, device, AclService::DesktopStream);
                    RemoteDeviceCard {
                        device: device.clone(),
                        connected,
                        path_label,
                        mesh_ip,
                        can_terminal,
                        can_stream,
                    }
                })
                .collect::<Vec<_>>()
        })
    });

    let online = computed(move || {
        remote_devices.with(|rows| {
            rows.iter()
                .filter(|r| r.connected)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let offline = computed(move || {
        remote_devices.with(|rows| {
            rows.iter()
                .filter(|r| !r.connected)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let requests = computed(move || {
        ui.state.with(|s| {
            s.requests
                .first()
                .filter(|_| s.administrator)
                .cloned()
                .into_iter()
                .collect::<Vec<_>>()
        })
    });
    let inbound: Memo<Option<InboundFileOffer>> = computed(move || {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        return ui.state.with(|s| s.files.inbound_offer());
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        None
    });

    let tile_cols = computed(move || {
        let w = ui.devices_home.width.get();
        if w >= 920.0 {
            3u16
        } else if w >= 620.0 {
            2u16
        } else {
            1u16
        }
    });
    let device_cols = computed(move || {
        let w = ui.devices_home.width.get();
        if w >= 1080.0 {
            3u16
        } else if w >= 700.0 {
            2u16
        } else {
            1u16
        }
    });
    let padding = move || px(if ui.devices_home.width.get() < 780.0 { 14.0 } else { 28.0 });

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .content_offset(ui.devices_home.scroll_offset.get_untracked())
        .on_scroll(move |event: &ScrollEvent| ui.devices_home.scroll_offset.set(event.offset))
        .child(
            view()
                .flex_col()
                .gap(px(20.0))
                .px(padding)
                .py(px(18.0))
                // 1. Conditional Priority Strip (Join approval or Inbound file offer)
                .child(priority_strip(ui, requests, inbound, p))
                // 2. Apple Control Center Continuity Deck (3 tiles)
                .child(
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .child(lens_section_head(
                            "跨设备协同",
                            Some("在你的设备间无缝流动"),
                            p,
                        ))
                        .child(
                            view()
                                .grid()
                                .grid_cols(tile_cols)
                                .gap(px(12.0))
                                .child(kvm_tile(ui, p))
                                .child(clipboard_tile(ui, clip_opts_open, p))
                                .child(notifications_tile(ui, p)),
                        )
                        .child(when(clip_opts_open, move || {
                            clipboard_options_bar(ui, clip_opts_open, p)
                        })),
                )
                // 3. Apple Home Remote Device Hardware Gallery
                .child(
                    view()
                        .flex_col()
                        .gap(px(12.0))
                        .child(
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
                                        .child(
                                            text("我的设备")
                                                .text_size(px(14.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text_1),
                                        )
                                        .child(
                                            text(move || {
                                                let count = online.with(Vec::len);
                                                format!("{count} 台在线")
                                            })
                                            .text_size(px(12.0))
                                            .text_color(p.text_3),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            input()
                                                .w(px(204.0))
                                                .h(px(30.0))
                                                .px(px(10.0))
                                                .rounded(px(8.0))
                                                .bg(p.bg_card)
                                                .border_1()
                                                .border_color(p.border)
                                                .text_size(px(12.5))
                                                .text_color(p.text_1)
                                                .value(ui.devices_home.search)
                                                .on_change(move |v: &str| {
                                                    ui.devices_home.search.set(v.to_owned())
                                                })
                                                .placeholder("搜索设备名称或节点 ID"),
                                        )
                                        .child(action_button_sm(
                                            "文件传输",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || {
                                                #[cfg(any(
                                                    windows,
                                                    target_os = "android",
                                                    test,
                                                    not(feature = "host-runtime")
                                                ))]
                                                ui.open_files(None);
                                            },
                                        ))
                                        .child(action_button_sm(
                                            "本机共享 ›",
                                            ButtonVariant::Ghost,
                                            p,
                                            move || {
                                                let own_id = ui.state.with_untracked(|s| {
                                                    s.devices
                                                        .iter()
                                                        .find(|d| d.own)
                                                        .map(|d| d.id.clone())
                                                });
                                                if let Some(id) = own_id {
                                                    ui.open_detail(id, DeviceDetailTab::LocalServices);
                                                } else {
                                                    ui.navigate(Route::Settings);
                                                }
                                            },
                                        )),
                                ),
                        )
                        .child(when(
                            move || remote_devices.with(Vec::is_empty),
                            move || {
                                apple_tile(p)
                                    .items_center()
                                    .py(px(24.0))
                                    .child(empty_state(
                                        "还没有其他设备",
                                        "点击右上角「+ 添加设备」，把你的电脑或手机接入同一私有网络。",
                                        p,
                                    ))
                                    .child(action_button_sm(
                                        "添加第一台设备",
                                        ButtonVariant::Primary,
                                        p,
                                        move || ui.overlay.set(Some(Overlay::AddOrShare)),
                                    ))
                            },
                        ))
                        .child(when(
                            move || online.with(|rows| !rows.is_empty()),
                            move || {
                                view().grid().grid_cols(device_cols).gap(px(14.0)).child(each(
                                    online,
                                    |row| row.device.id.clone(),
                                    move |row, _| hardware_device_card(ui, row.get(), p),
                                ))
                            },
                        ))
                        .child(when(
                            move || offline.with(|rows| !rows.is_empty()),
                            move || {
                                view()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .child(
                                        text("当前离线 / 未就绪")
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_3),
                                    )
                                    .child(row_list(p).child(each(
                                        offline,
                                        |row| row.device.id.clone(),
                                        move |row, idx| offline_device_row(ui, row, idx, p),
                                    )))
                            },
                        )),
                ),
        )
        .into_element()
}

fn priority_strip(
    ui: Ui,
    requests: Memo<Vec<PendingRequest>>,
    inbound: Memo<Option<InboundFileOffer>>,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .gap(px(8.0))
        .child(each(
            requests,
            |r| (r.applicant.clone(), r.id.clone()),
            move |req, _| {
                let initial = req.get_untracked();
                let app_accept = initial.applicant.clone();
                let id_accept = initial.id.clone();
                let app_reject = initial.applicant.clone();
                let id_reject = initial.id.clone();
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(16.0))
                    .py(px(12.0))
                    .rounded(px(12.0))
                    .bg(p.banner_blue_bg)
                    .border_1()
                    .border_color(p.accent_border)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                text(move || {
                                    req.with(|r| {
                                        let who = r
                                            .display_name
                                            .clone()
                                            .unwrap_or_else(|| crate::short_id(&r.applicant).to_owned());
                                        format!("{who} 申请加入你的私有网络")
                                    })
                                })
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.note_blue_ink),
                            )
                            .child(
                                text(move || {
                                    req.with(|r| {
                                        format!(
                                            "节点 ID：{}",
                                            crate::ui_kit::grouped_node_id(&r.applicant)
                                        )
                                    })
                                })
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .gap(px(6.0))
                            .child(action_button_sm(
                                "批准加入",
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    ui.send(Action::Decide(
                                        app_accept.clone(),
                                        id_accept.clone(),
                                        true,
                                    ));
                                },
                            ))
                            .child(action_button_sm(
                                "拒绝",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    ui.send(Action::Decide(
                                        app_reject.clone(),
                                        id_reject.clone(),
                                        false,
                                    ));
                                },
                            )),
                    )
            },
        ))
        .child(dynamic(move || {
            inbound.get().map(|offer| {
                let peer_name = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &offer.peer_id));
                let peer_open = offer.peer_id.clone();
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(16.0))
                    .py(px(12.0))
                    .rounded(px(12.0))
                    .bg(p.green_soft)
                    .border_1()
                    .border_color(p.green_border)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                text(format!("{peer_name} 发来文件：{}", offer.name))
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.green_ink),
                            )
                            .child(
                                text("确认接收后将保存到本机默认接收目录。")
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    )
                    .child(action_button_sm(
                        "查看并接收 ›",
                        ButtonVariant::Primary,
                        p,
                        move || {
                            #[cfg(any(
                                windows,
                                target_os = "android",
                                test,
                                not(feature = "host-runtime")
                            ))]
                            ui.open_files(Some(peer_open.clone()));
                        },
                    ))
            })
        }))
}

fn kvm_tile(ui: Ui, p: UiPalette) -> View {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let kvm = computed(move || {
            ui.state.with(|s| {
                let st = s.desktop_input.status();
                (
                    st.enabled,
                    st.controlling.map(|k| k.to_string()),
                    st.controlled_by.map(|k| k.to_string()),
                    st.arrangement.as_ref().map(|a| a.placements().len()).unwrap_or(0),
                )
            })
        });
        apple_tile(p)
            .justify_between()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(icon_view(UiIcon::CrossScreen, 18.0, p.accent))
                            .child(
                                text("共享键鼠")
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(dynamic(move || {
                        let (enabled, active_target, controlled_by, _) = kvm.get();
                        if controlled_by.is_some() {
                            badge("正在被控制", Tone::Amber, p)
                        } else if active_target.is_some() {
                            badge("控制远端中", Tone::Blue, p)
                        } else if enabled {
                            badge("已开启", Tone::Green, p)
                        } else {
                            badge("已关闭", Tone::Neutral, p)
                        }
                    })),
            )
            .child(
                text(move || {
                    let (enabled, active_target, controlled_by, screens) = kvm.get();
                    if let Some(peer) = controlled_by {
                        let name = ui.state.with_untracked(|s| crate::peer_label(&s.devices, &peer));
                        format!("当前由 {name} 控制本机鼠标与键盘")
                    } else if let Some(peer) = active_target {
                        let name = ui.state.with_untracked(|s| crate::peer_label(&s.devices, &peer));
                        format!("鼠标位于 {name} 屏幕中")
                    } else if enabled && screens > 0 {
                        format!("已排列 {screens} 台设备 · 滑过边缘无缝跨屏")
                    } else if enabled {
                        "已开启 · 点击「编辑屏幕摆放」排列多台电脑".to_owned()
                    } else {
                        "一套鼠标键盘在多台电脑间自由滑动".to_owned()
                    }
                })
                .text_size(px(12.0))
                .text_color(p.text_2),
            )
            .child(dynamic(move || {
                let (enabled, active_target, controlled_by, _) = kvm.get();
                let mut actions = view().flex_row().flex_wrap().gap(px(6.0));
                if active_target.is_some() || controlled_by.is_some() {
                    actions = actions.child(action_button_sm(
                        "一键强制释放／归还键鼠",
                        ButtonVariant::Danger,
                        p,
                        move || {
                            ui.send(Action::DesktopInput(
                                crate::desktop_input::Action::ForceRelease,
                            ));
                        },
                    ));
                }
                actions
                    .child(action_button_sm(
                        if enabled { "关闭" } else { "开启" },
                        if enabled {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Primary
                        },
                        p,
                        move || {
                            ui.send(Action::DesktopInput(crate::desktop_input::Action::Enable(
                                !enabled,
                            )));
                        },
                    ))
                    .child(action_button_sm(
                        "编辑屏幕摆放",
                        ButtonVariant::Ghost,
                        p,
                        move || {
                            ui.cross_tab.set(CrossTab::Input);
                            ui.navigate(Route::Cross);
                        },
                    ))
            }))
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        let _ = ui;
        apple_tile(p)
            .justify_between()
            .child(
                text("共享键鼠")
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_1),
            )
            .child(
                text("桌面端支持多屏键鼠共享。")
                    .text_size(px(12.0))
                    .text_color(p.text_3),
            )
    }
}

fn clipboard_tile(ui: Ui, opts_open: Signal<bool>, p: UiPalette) -> View {
    let clip = computed(move || {
        ui.state.with(|s| {
            s.clipboard
                .as_ref()
                .map(|c| (c.enabled(), c.allowed_count()))
                .unwrap_or((false, 0))
        })
    });
    apple_tile(p)
        .justify_between()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon_view(UiIcon::Clipboard, 18.0, p.accent))
                        .child(
                            text("通用剪贴板")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(dynamic(move || {
                    let (enabled, _) = clip.get();
                    badge(
                        if enabled { "已开启" } else { "已关闭" },
                        if enabled { Tone::Green } else { Tone::Neutral },
                        p,
                    )
                })),
        )
        .child(
            text(move || {
                let (enabled, allowed) = clip.get();
                let mut parts = Vec::new();
                if ui.clipboard_allow_text.get() {
                    parts.push("文字");
                }
                if ui.clipboard_allow_image.get() {
                    parts.push("图片");
                }
                if ui.clipboard_allow_file.get() {
                    parts.push("文件");
                }
                let fmt = if parts.is_empty() {
                    "未选格式".to_owned()
                } else {
                    parts.join("·")
                };
                if enabled {
                    format!("{fmt} · 已授权 {allowed} 台设备")
                } else {
                    format!("开启后自动同步剪贴板（{fmt}）")
                }
            })
            .text_size(px(12.0))
            .text_color(p.text_2),
        )
        .child(dynamic(move || {
            let (enabled, _) = clip.get();
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(action_button_sm(
                    if enabled {
                        "关闭剪贴板接力"
                    } else {
                        "开启剪贴板接力"
                    },
                    if enabled {
                        ButtonVariant::Secondary
                    } else {
                        ButtonVariant::Primary
                    },
                    p,
                    move || ui.send(Action::ClipboardEnabled(!enabled)),
                ))
                .child(action_button_sm("选项 ›", ButtonVariant::Ghost, p, move || {
                    opts_open.update(|v| *v = !*v);
                }))
                .child(action_button_sm("白名单", ButtonVariant::Ghost, p, move || {
                    ui.cross_tab.set(CrossTab::Clipboard);
                    ui.navigate(Route::Cross);
                }))
        }))
}

fn clipboard_options_bar(ui: Ui, opts_open: Signal<bool>, p: UiPalette) -> View {
    apple_tile(p)
        .p(px(14.0))
        .gap(px(10.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text("通用剪贴板同步偏好")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(action_button_sm("完成", ButtonVariant::Ghost, p, move || {
                    opts_open.set(false)
                })),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(text("同步内容：").text_size(px(12.0)).text_color(p.text_2))
                .child(dynamic(move || {
                    let on = ui.clipboard_allow_text.get();
                    action_button_sm(
                        if on { "✓ 文本与富文本" } else { "文本与富文本" },
                        if on {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        },
                        p,
                        move || ui.set_clipboard_format_pref("text", !on),
                    )
                }))
                .child(dynamic(move || {
                    let on = ui.clipboard_allow_image.get();
                    action_button_sm(
                        if on { "✓ 截图与图片" } else { "截图与图片" },
                        if on {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        },
                        p,
                        move || ui.set_clipboard_format_pref("image", !on),
                    )
                }))
                .child(dynamic(move || {
                    let on = ui.clipboard_allow_file.get();
                    action_button_sm(
                        if on { "✓ 文件选区" } else { "文件选区" },
                        if on {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        },
                        p,
                        move || ui.set_clipboard_format_pref("file", !on),
                    )
                })),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(text("文件上限：").text_size(px(12.0)).text_color(p.text_2))
                .child(dynamic(move || {
                    let cur = ui.clipboard_max_file_mb.get();
                    let options: [(Option<u64>, &str); 4] = [
                        (Some(25), "25 MB"),
                        (Some(100), "100 MB"),
                        (Some(500), "500 MB"),
                        (None, "不限制"),
                    ];
                    options.into_iter().fold(
                        view().flex_row().flex_wrap().gap(px(5.0)),
                        |row, (val, label)| {
                            row.child(action_button_sm(
                                label,
                                if cur == val {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || ui.set_clipboard_max_file_mb(val),
                            ))
                        },
                    )
                })),
        )
}

fn notifications_tile(ui: Ui, p: UiPalette) -> View {
    let active = computed(move || ui.state.with(crate::notifications_v3::active));
    let count = computed(move || ui.notification_badge_count());
    apple_tile(p)
        .justify_between()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon_view(UiIcon::Activity, 18.0, p.accent))
                        .child(
                            text("跨设备通知")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(dynamic(move || {
                    let c = count.get();
                    if c > 0 {
                        badge(format!("{c} 条未读"), Tone::Blue, p)
                    } else if active.get() {
                        badge("就绪", Tone::Green, p)
                    } else {
                        badge("待联机", Tone::Neutral, p)
                    }
                })),
        )
        .child(
            text("将手机或常用电脑的系统通知同步到本机查看与回复。")
                .text_size(px(12.0))
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(action_button_sm(
                    "查看通知 ›",
                    ButtonVariant::Secondary,
                    p,
                    move || ui.overlay.set(Some(Overlay::Notifications)),
                ))
                .child(action_button_sm(
                    "设置 ›",
                    ButtonVariant::Ghost,
                    p,
                    move || ui.navigate(Route::Settings),
                )),
        )
}

fn hardware_device_card(ui: Ui, item: RemoteDeviceCard, p: UiPalette) -> AnyElement {
    let id = item.device.id.clone();
    let name = device_label(&item.device);
    let path_label = item.path_label.clone();

    let id_stream = id.clone();
    let id_files = id.clone();
    let id_detail = id.clone();
    let id_drop = id.clone();
    let name_term = name.clone();
    let can_stream = item.can_stream;
    let can_terminal = item.can_terminal;
    let mesh_ip = item.mesh_ip.clone();

    let preview_stage = view()
        .flex_col()
        .justify_between()
        .h(px(92.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(p.bg_subtle)
        .border_1()
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(view().size(px(8.0)).rounded_full().bg(p.green))
                        .child(text(path_label).text_size(px(11.0)).text_color(p.text_2)),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(dynamic(move || {
                            (ui.dev_lens_enabled.get() && can_terminal).then(|| {
                                let target = name_term.clone();
                                action_button_sm("终端", ButtonVariant::Secondary, p, move || {
                                    let pref = ui.preferred_terminal.get_untracked();
                                    match terminal_launch::launch_or_copy(&target, None, &pref) {
                                        LaunchOutcome::Launched(c) => {
                                            ui.show_toast(format!("已打开终端：{c}"))
                                        }
                                        LaunchOutcome::Copied(c) => {
                                            ui.show_toast(format!("已复制命令：{c}"))
                                        }
                                        LaunchOutcome::Failed(m) => ui.show_toast(m),
                                    }
                                })
                            })
                        })),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_end()
                .justify_between()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon_view(UiIcon::Devices, 22.0, p.text_1))
                        .child(
                            text(name.clone())
                                .text_size(px(15.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(dynamic(move || {
                    let ip = mesh_ip.clone();
                    (ui.mesh_lens_enabled.get())
                        .then_some(ip)
                        .flatten()
                        .map(|ip_val| {
                            let ip_copy = ip_val.clone();
                            nsh_base::button()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .bg(p.bg_card)
                                .border_1()
                                .border_color(p.border)
                                .on_press(move || {
                                    set_clipboard(ip_copy.clone());
                                    ui.show_toast(format!("已复制私网地址 {}", ip_copy));
                                })
                                .child(text(ip_val).text_size(px(11.0)).text_color(p.text_2))
                        })
                })),
        );

    let card_view = apple_tile(p)
        .p(px(12.0))
        .gap(px(10.0))
        .child(preview_stage)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child({
                            #[cfg(any(windows, test, not(feature = "host-runtime")))]
                            {
                                let peer = id_stream.clone();
                                action_button_sm(
                                    "看桌面",
                                    ButtonVariant::Primary,
                                    p,
                                    move || {
                                        // 1-step direct Parsec hardware stream launch!
                                        ui.desktop_stream.select_peer(peer.clone());
                                        ui.send(Action::DesktopStream(
                                            crate::desktop_stream::Action::Open(peer.clone()),
                                        ));
                                    },
                                )
                                .disabled(!can_stream)
                            }
                            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                            {
                                let _ = (id_stream, can_stream);
                                view()
                            }
                        })
                        .child(action_button_sm(
                            "发文件",
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                #[cfg(any(
                                    windows,
                                    target_os = "android",
                                    test,
                                    not(feature = "host-runtime")
                                ))]
                                ui.open_files(Some(id_files.clone()));
                                #[cfg(not(any(
                                    windows,
                                    target_os = "android",
                                    test,
                                    not(feature = "host-runtime")
                                )))]
                                let _ = &id_files;
                            },
                        )),
                )
                .child(action_button_sm("详情 ›", ButtonVariant::Ghost, p, move || {
                    ui.open_detail(id_detail.clone(), DeviceDetailTab::Overview);
                })),
        );

    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    let card_view = card_view.on_file_drop(move |event: &FileDropEvent| {
        #[cfg(windows)]
        crate::shares::accept_drop(ui, event);
        #[cfg(not(windows))]
        let _ = (ui, event);
        ui.open_files(Some(id_drop.clone()));
    });
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    let _ = id_drop;

    card_view.into_element()
}

fn offline_device_row(
    ui: Ui,
    item: ReadSignal<RemoteDeviceCard>,
    index: ReadSignal<usize>,
    p: UiPalette,
) -> AnyElement {
    let id = item.with_untracked(|i| i.device.id.clone());
    let short = crate::short_id(&id).to_owned();
    row_item(p, false)
        .border_t(move || px(if index.get() == 0 { 0.0 } else { 1.0 }))
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(view().size(px(8.0)).rounded_full().bg(p.dot_offline))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            text(move || item.with(|i| device_label(&i.device)))
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        )
                        .child(text(format!("离线 · {short}")).text_size(px(11.5)).text_color(p.text_3)),
                ),
        )
        .child(action_button_sm("详情 ›", ButtonVariant::Ghost, p, move || {
            ui.open_detail(id.clone(), DeviceDetailTab::Overview);
        }))
        .into_element()
}

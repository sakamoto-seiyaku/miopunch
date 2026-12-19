//! Scheme E2 Daily Lens (1:1 aligned with scheme-3-full.html):
//! - Conditional priority ribbons: pending join approval (full grouped NodeId + approve/reject),
//!   inbound file offer, and network-paused amber ribbon (click to resume)
//! - 3 Apple Control Center Continuity tiles (`1.32fr 1fr 1fr` on wide viewports):
//!   Shared Mouse/Keyboard (green switch + 54px mini topology + `编排屏幕 ›`),
//!   Universal Clipboard (blue switch + blue active highlight + `选项 ›`),
//!   Cross-Device Notifications (green switch + live preview summary + `选项 ›`)
//! - Apple Home Hardware Gallery of remote online desktop devices:
//!   156px dark-bezel gradient screen stage (1-click Parsec stream), meta row (name + IP pill + exception chips),
//!   full-width `[↑ 发文件]` + optional Dev `[终端]` + `[•••]` actions, Windows file drag-and-drop overlay
//! - 60px compact bars for headless servers (`DesktopStream.supported == Some(false)`)
//! - Collapsed single-line capsule for offline devices (`当前离线 (N 台) ▾`) with keyed `each(...)` expansion

use miocube_types::{
    NodeId,
    host_ipc::AclService,
    notifications::NotificationPreviewPolicy as Preview,
};
use nsh_base::button;
#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
use nsh_core::element::{FileDragEvent, FileDropEvent};
use nsh_core::{
    Color, PointerEvents,
    element::{AnyElement, dynamic, each, set_clipboard, when},
    prelude::*,
};

#[cfg(any(windows, test, not(feature = "host-runtime")))]
use miocube_types::desktop_input::Rect as DeskRect;

use crate::{
    AddDeviceSheetPage, NotifSheetPage, Overlay, Route, Ui,
    devices_v3::InboundFileOffer,
    node::{Action, Device, PendingRequest, Snapshot},
    terminal_launch::{self, LaunchOutcome},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, UiPalette, action_button_sm, empty_state, grouped_node_id, ios_switch,
    },
};

#[derive(Clone, PartialEq)]
struct RemoteDeviceCard {
    device: Device,
    connected: bool,
    path_label: String,
    mesh_ip: Option<String>,
    mesh_conflict: bool,
    exit_route_label: Option<String>,
    can_terminal: bool,
    can_stream: bool,
    is_headless: bool,
    kvm_disabled: bool,
    clip_disabled: bool,
    ws_count: usize,
    top_ws: Option<String>,
}

fn card_shadow() -> BoxShadow {
    BoxShadow {
        offset_y: px(2.0),
        blur: px(10.0),
        color: Color::rgba(15, 23, 42, 14),
        ..BoxShadow::default()
    }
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

fn peer_is_headless(snapshot: &Snapshot, device: &Device) -> bool {
    let Ok(node_id) = device.id.parse::<NodeId>() else {
        return false;
    };
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.remote_acl.as_ref())
        .and_then(|acl| {
            acl.services
                .iter()
                .find(|s| s.provider == node_id && s.service == AclService::DesktopStream)
        })
        .is_some_and(|row| row.supported == Some(false))
}

fn peer_clipboard_explicitly_off(snapshot: &Snapshot, device: &Device) -> bool {
    let Ok(node_id) = device.id.parse::<NodeId>() else {
        return false;
    };
    let clip_on = snapshot.clipboard.as_ref().is_some_and(|c| c.enabled());
    if !clip_on {
        return false;
    }
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| {
            acl.services
                .iter()
                .find(|s| s.service == AclService::Clipboard)
        })
        .is_some_and(|row| row.peer_rules.get(&node_id) == Some(&false))
}

fn peer_kvm_explicitly_off(snapshot: &Snapshot, device: &Device) -> bool {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let st = snapshot.desktop_input.status();
        if !st.enabled {
            return false;
        }
        let Ok(node_id) = device.id.parse::<NodeId>() else {
            return false;
        };
        let Ok(vk) = device.id.parse() else {
            return false;
        };
        !st.permitted_members.contains(&vk)
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        let _ = (snapshot, device);
        false
    }
}

fn peer_exit_route_label(snapshot: &Snapshot, device: &Device) -> Option<String> {
    let vn = snapshot.virtual_network.as_ref()?;
    if !vn.enabled {
        return None;
    }
    let vk = crate::node::virtual_network_key(&device.id).ok()?;
    vn.routes.iter().find_map(|route| {
        if route.local_accepted && route.active_provider == Some(vk) {
            Some(
                route
                    .label
                    .clone()
                    .filter(|l| !l.trim().is_empty())
                    .unwrap_or_else(|| route.prefix.clone()),
            )
        } else {
            None
        }
    })
}

fn wallpaper_palette(seed: &str) -> (Color, Color, Color) {
    let hash = seed
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    match hash % 4 {
        0 => (
            rgb(0x1e3a5f).to_packed(),
            rgb(0x2c5e9e).to_packed(),
            rgb(0x5aa0d6).to_packed(),
        ),
        1 => (
            rgb(0x1f2437).to_packed(),
            rgb(0x374166).to_packed(),
            rgb(0x6379a8).to_packed(),
        ),
        2 => (
            rgb(0x2b2d42).to_packed(),
            rgb(0x4a557a).to_packed(),
            rgb(0x7e8db4).to_packed(),
        ),
        _ => (
            rgb(0x163047).to_packed(),
            rgb(0x28628a).to_packed(),
            rgb(0x4ba3b5).to_packed(),
        ),
    }
}

fn preview_policy_label(policy: Preview) -> &'static str {
    match policy {
        Preview::Always => "始终显示内容",
        Preview::WhenUnlocked => "解锁后预览",
        Preview::Never => "仅显示来源",
    }
}

fn format_bytes_short(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn open_desktop_stream(ui: Ui, peer: String, display_index: Option<usize>) {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        ui.desktop_stream.select_peer(peer.clone());
        let action = match display_index {
            Some(display_index) => crate::desktop_stream::Action::OpenDisplay {
                peer,
                display_index,
                view_only: false,
            },
            None => crate::desktop_stream::Action::Open(peer),
        };
        ui.send(Action::DesktopStream(action));
    }
    #[cfg(all(target_os = "android", feature = "host-runtime", not(test)))]
    {
        let _ = display_index;
        let label = ui
            .state
            .with_untracked(|s| crate::peer_label(&s.devices, &peer));
        crate::device_services_v3::android_watch_desktop(peer, label, ui.message);
    }
    #[cfg(all(
        not(any(windows, test, not(feature = "host-runtime"))),
        not(all(target_os = "android", feature = "host-runtime", not(test)))
    ))]
    {
        let _ = (peer, display_index);
        ui.show_toast("当前平台暂不支持桌面串流查看。".into());
    }
}

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
fn handle_card_file_drop(ui: Ui, peer: String, name: String, event: &FileDropEvent) {
    #[cfg(windows)]
    {
        if event.uris.is_empty() {
            return;
        }
        let prev_sel = ui.state.with_untracked(|s| s.files.selection_id());
        crate::shares::accept_drop(ui, event);
        ui.show_toast(format!("正在准备向 {name} 发送文件…"));
        ui.owner.run(move || {
            let peer_submit = peer.clone();
            let name_toast = name.clone();
            spawn(async move {
                for _ in 0..180 {
                    nsh_core::element::next_frame().await;
                    let next_sel = ui.state.with_untracked(|s| s.files.selection_id());
                    if let Some(sel_id) = next_sel
                        && Some(sel_id) != prev_sel
                    {
                        ui.send(Action::Files(crate::shares::Action::Submit {
                            selection: sel_id,
                            peer: peer_submit,
                        }));
                        ui.show_toast(format!("已开始向 {name_toast} 发送文件"));
                        return;
                    }
                }
                ui.overlay.set(Some(Overlay::SendFile { peer: Some(peer) }));
            });
        });
    }
    #[cfg(not(windows))]
    {
        let _ = (name, event);
        ui.overlay.set(Some(Overlay::SendFile { peer: Some(peer) }));
    }
}

pub(crate) fn render(ui: Ui, p: UiPalette) -> AnyElement {
    let offline_expanded = signal(false);

    let remote_devices = computed(move || {
        ui.state.with(|snapshot| {
            snapshot
                .devices
                .iter()
                .filter(|d| !d.own)
                .map(|device| {
                    let (path_label, connected, _) =
                        crate::devices_v3::device_connection(snapshot, device);
                    let vaddrs = crate::devices_v3::device_virtual_addresses(snapshot, device);
                    let mesh_conflict = vaddrs.as_ref().is_some_and(|a| a.conflict);
                    let mesh_ip = vaddrs.and_then(|a| a.ipv4.or(a.ipv6));
                    let exit_route_label = peer_exit_route_label(snapshot, device);
                    let can_terminal = peer_can_service(snapshot, device, AclService::Terminal);
                    let can_stream = peer_can_service(snapshot, device, AclService::DesktopStream);
                    let is_headless = peer_is_headless(snapshot, device);
                    let kvm_disabled = !is_headless && peer_kvm_explicitly_off(snapshot, device);
                    let clip_disabled = peer_clipboard_explicitly_off(snapshot, device);
                    let (ws_count, top_ws) = snapshot
                        .terminal_workspaces
                        .get(&device.id)
                        .map(|w| (w.workspaces.len(), w.workspaces.first().cloned()))
                        .unwrap_or((0, None));
                    RemoteDeviceCard {
                        device: device.clone(),
                        connected,
                        path_label,
                        mesh_ip,
                        mesh_conflict,
                        exit_route_label,
                        can_terminal,
                        can_stream,
                        is_headless,
                        kvm_disabled,
                        clip_disabled,
                        ws_count,
                        top_ws,
                    }
                })
                .collect::<Vec<_>>()
        })
    });

    let online_visual = computed(move || {
        remote_devices.with(|rows| {
            rows.iter()
                .filter(|r| r.connected && !r.is_headless)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let online_headless = computed(move || {
        remote_devices.with(|rows| {
            rows.iter()
                .filter(|r| r.connected && r.is_headless)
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
            if s.administrator {
                s.requests.clone()
            } else {
                Vec::new()
            }
        })
    });
    let inbound: Memo<Option<InboundFileOffer>> = computed(move || {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        return ui.state.with(|s| s.files.inbound_offer());
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        None
    });
    let paused = computed(move || ui.state.with(|s| s.network_paused));

    let device_cols = computed(move || {
        let w = ui.devices_home.width.get();
        if w >= 1040.0 {
            3u16
        } else if w >= 620.0 {
            2u16
        } else {
            1u16
        }
    });
    let padding_x = move || px(if ui.devices_home.width.get() < 780.0 { 14.0 } else { 20.0 });

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .content_offset(ui.devices_home.scroll_offset.get_untracked())
        .on_scroll(move |event: &ScrollEvent| ui.devices_home.scroll_offset.set(event.offset))
        .child(
            view()
                .flex_col()
                .gap(px(18.0))
                .px(padding_x)
                .pt(px(18.0))
                .pb(px(88.0))
                // 1. Conditional Priority Ribbons (Join approvals, Inbound file offer, Network paused)
                .child(priority_strip(ui, requests, inbound, paused, p))
                // 2. 3 Apple Control Center Continuity Tiles (1.32fr 1fr 1fr on desktop)
                .child(
                    view()
                        .grid()
                        .grid_template_columns(move || {
                            let w = ui.devices_home.width.get();
                            SharedString::from(if w >= 960.0 {
                                "1.32fr 1fr 1fr"
                            } else if w >= 760.0 {
                                "1.25fr 1fr 1fr"
                            } else if w >= 580.0 {
                                "1fr 1fr"
                            } else {
                                "1fr"
                            })
                        })
                        .gap(px(14.0))
                        .child(
                            kvm_tile(ui, paused, p).col_span(move || {
                                let w = ui.devices_home.width.get();
                                if (580.0..760.0).contains(&w) {
                                    2u16
                                } else {
                                    1u16
                                }
                            }),
                        )
                        .child(clipboard_tile(ui, paused, p))
                        .child(notifications_tile(ui, paused, p)),
                )
                // 3. Hardware Device Gallery + Headless Bars + Collapsed Offline Bar
                .child(
                    view()
                        .flex_col()
                        .gap(px(14.0))
                        .child(when(
                            move || remote_devices.with(Vec::is_empty),
                            move || {
                                view()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(10.0))
                                    .p(px(24.0))
                                    .rounded(px(22.0))
                                    .bg(p.bg_card)
                                    .border_1()
                                    .border_color(p.border)
                                    .shadow([card_shadow()])
                                    .child(empty_state(
                                        "还没有其他设备",
                                        "点击右上角「+ 添加设备」，把你的电脑或手机接入同一私有网络。",
                                        p,
                                    ))
                                    .child(action_button_sm(
                                        "添加第一台设备",
                                        ButtonVariant::Primary,
                                        p,
                                        move || {
                                            ui.overlay
                                                .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)));
                                            let can_invite = ui.state.with_untracked(|s| {
                                                s.administrator
                                                    && !matches!(
                                                        s.service_access_tier,
                                                        Some(miocube_types::host_ipc::LocalApiAccessTier::ReadOnly)
                                                    )
                                            });
                                            if can_invite {
                                                ui.send(Action::Invite);
                                            }
                                        },
                                    ))
                            },
                        ))
                        .child(when(
                            move || online_visual.with(|rows| !rows.is_empty()),
                            move || {
                                view()
                                    .grid()
                                    .grid_cols(device_cols)
                                    .gap(px(16.0))
                                    .child(each(
                                        online_visual,
                                        |row| row.device.id.clone(),
                                        move |row, _| hardware_device_card(ui, row, p),
                                    ))
                            },
                        ))
                        .child(when(
                            move || online_headless.with(|rows| !rows.is_empty()),
                            move || {
                                view().flex_col().gap(px(10.0)).child(each(
                                    online_headless,
                                    |row| row.device.id.clone(),
                                    move |row, _| headless_device_bar(ui, row, p),
                                ))
                            },
                        ))
                        .child(when(
                            move || offline.with(|rows| !rows.is_empty()),
                            move || offline_section(ui, offline, offline_expanded, p),
                        )),
                ),
        )
        .into_element()
}

fn priority_strip(
    ui: Ui,
    requests: Memo<Vec<PendingRequest>>,
    inbound: Memo<Option<InboundFileOffer>>,
    paused: Memo<bool>,
    p: UiPalette,
) -> View {
    let has_any = computed(move || {
        paused.get()
            || requests.with(|r| !r.is_empty())
            || inbound.with(Option::is_some)
    });
    view()
        .flex_col()
        .gap(move || px(if has_any.get() { 10.0 } else { 0.0 }))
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
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(14.0))
                    .bg(p.banner_blue_bg)
                    .border_1()
                    .border_color(p.accent_border)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .flex_1()
                            .min_w(px(200.0))
                            .child(icon_view(UiIcon::Devices, 18.0, p.accent))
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
                                                    .unwrap_or_else(|| {
                                                        crate::short_id(&r.applicant).to_owned()
                                                    });
                                                format!("新设备申请加入 · {who}")
                                            })
                                        })
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.note_blue_ink),
                                    )
                                    .child(
                                        text(move || {
                                            req.with(|r| {
                                                format!(
                                                    "节点 ID：{}",
                                                    grouped_node_id(&r.applicant)
                                                )
                                            })
                                        })
                                        .font_family("Consolas, monospace")
                                        .text_size(px(11.5))
                                        .text_color(p.text_2),
                                    ),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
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
                            ))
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
                            )),
                    )
            },
        ))
        .child(dynamic(move || {
            inbound.get().map(|offer| {
                let peer_name = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &offer.peer_id));
                let size_str = format_bytes_short(offer.size_bytes);
                let task_accept = offer.task_id.clone();
                let task_reject = offer.task_id.clone();
                let peer_open = offer.peer_id.clone();
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(14.0))
                    .bg(p.green_soft)
                    .border_1()
                    .border_color(p.green_border)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(9.0))
                            .child(icon_view(UiIcon::File, 17.0, p.green_ink))
                            .child(
                                view()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        text(format!(
                                            "{peer_name} 发来文件：{}（{size_str}）",
                                            offer.name
                                        ))
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.green_ink),
                                    )
                                    .child(
                                        text("确认接收后将保存到本机默认接收目录。")
                                            .text_size(px(11.5))
                                            .text_color(p.text_2),
                                    ),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(action_button_sm(
                                "拒绝",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    #[cfg(any(
                                        windows,
                                        target_os = "android",
                                        test,
                                        not(feature = "host-runtime")
                                    ))]
                                    ui.send(Action::Files(crate::shares::Action::Decide {
                                        task: task_reject.clone(),
                                        approve: false,
                                    }));
                                    #[cfg(not(any(
                                        windows,
                                        target_os = "android",
                                        test,
                                        not(feature = "host-runtime")
                                    )))]
                                    let _ = &task_reject;
                                },
                            ))
                            .child(action_button_sm(
                                "接收",
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    #[cfg(any(
                                        windows,
                                        target_os = "android",
                                        test,
                                        not(feature = "host-runtime")
                                    ))]
                                    ui.send(Action::Files(crate::shares::Action::Decide {
                                        task: task_accept.clone(),
                                        approve: true,
                                    }));
                                    #[cfg(not(any(
                                        windows,
                                        target_os = "android",
                                        test,
                                        not(feature = "host-runtime")
                                    )))]
                                    let _ = &task_accept;
                                },
                            ))
                            .child(action_button_sm(
                                "详情 ›",
                                ButtonVariant::Ghost,
                                p,
                                move || {
                                    #[cfg(any(
                                        windows,
                                        target_os = "android",
                                        test,
                                        not(feature = "host-runtime")
                                    ))]
                                    ui.open_files(Some(peer_open.clone()));
                                    #[cfg(not(any(
                                        windows,
                                        target_os = "android",
                                        test,
                                        not(feature = "host-runtime")
                                    )))]
                                    let _ = &peer_open;
                                },
                            )),
                    )
            })
        }))
        .child(when(paused, move || {
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(14.0))
                .bg(p.amber_soft)
                .border_1()
                .border_color(p.amber_border)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(9.0))
                        .child(icon_view(UiIcon::Pause, 16.0, p.amber_ink))
                        .child(
                            text("同步已暂停 · 键鼠、剪贴板与通知暂时不会在设备间互通")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.amber_ink),
                        ),
                )
                .child(action_button_sm(
                    "恢复同步",
                    ButtonVariant::Primary,
                    p,
                    move || ui.send(Action::ResumeNetwork),
                ))
        }))
}

fn bento_icon_box(icon: UiIcon, active: bool, soft: bool, p: UiPalette) -> View {
    let (bg, stroke) = if active && soft {
        (Color::rgba(0, 122, 255, 34), p.accent)
    } else if active {
        (p.accent, Color::rgba(255, 255, 255, 255))
    } else {
        (rgb(0xf0f1f5).to_packed(), p.text_2)
    };
    view()
        .size(px(28.0))
        .rounded(px(9.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .bg(bg)
        .child(icon_view(icon, 15.0, stroke))
}

fn bento_footer_link(label: &'static str, p: UiPalette, on_press: impl Fn() + 'static) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(label)))
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(6.0))
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(Color::rgba(0, 122, 255, 24)))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.accent),
        )
        .into_element()
}

fn kvm_tile(ui: Ui, paused: Memo<bool>, p: UiPalette) -> View {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let kvm = computed(move || {
            ui.state.with(|s| {
                let st = s.desktop_input.status();
                (
                    st.capable,
                    st.enabled,
                    st.controlling.map(|k| k.to_string()),
                    st.controlled_by.map(|k| k.to_string()),
                    st.arrangement
                        .as_ref()
                        .map(|a| a.placements().len())
                        .unwrap_or(0),
                )
            })
        });
        let active_on = computed(move || !paused.get() && kvm.with(|v| v.1));
        view()
            .flex_col()
            .justify_between()
            .min_h(px(116.0))
            .px(px(15.0))
            .py(px(13.0))
            .rounded(px(18.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .shadow([card_shadow()])
            .opacity(move || if paused.get() { 0.62_f32 } else { 1.0_f32 })
            // Header row: left clickable title + right independent green Switch
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        button()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || ui.overlay.set(Some(Overlay::DeskMat)))
                            .child(dynamic(move || {
                                bento_icon_box(UiIcon::CrossScreen, active_on.get(), false, p)
                            }))
                            .child(
                                text("共享键鼠")
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(dynamic(move || {
                        let (capable, _, _, _, _) = kvm.get();
                        let disabled = paused.get() || !capable;
                        ios_switch(
                            Some(SharedString::from("开关共享键鼠")),
                            move || active_on.get(),
                            disabled,
                            false,
                            move |next| {
                                ui.send(Action::DesktopInput(
                                    crate::desktop_input::Action::Enable(next),
                                ));
                            },
                            p,
                        )
                    })),
            )
            // Middle 54px mini topology canvas (clickable -> DeskMat)
            .child(mini_topology_preview(ui, active_on, p))
            // Bottom footer: left status micro-text + right ONLY `编排屏幕 ›`
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .mt(px(6.0))
                    .child(
                        text(move || {
                            if paused.get() {
                                return "已暂停".to_owned();
                            }
                            let (_, enabled, controlling, controlled_by, docked) = kvm.get();
                            if let Some(peer) = controlled_by {
                                let name = ui
                                    .state
                                    .with_untracked(|s| crate::peer_label(&s.devices, &peer));
                                format!("正被 {name} 控制")
                            } else if let Some(peer) = controlling {
                                let name = ui
                                    .state
                                    .with_untracked(|s| crate::peer_label(&s.devices, &peer));
                                format!("鼠标正在 {name} 屏幕")
                            } else if !enabled {
                                "已关闭 · 轻点右上角开启".to_owned()
                            } else if docked > 0 {
                                format!("已排齐 {docked} 台电脑 · 滑过边缘跨屏")
                            } else {
                                "点击右侧编排多屏布局".to_owned()
                            }
                        })
                        .text_size(px(11.0))
                        .text_color(p.text_3)
                        .truncate()
                        .flex_1(),
                    )
                    .child(bento_footer_link("编排屏幕 ›", p, move || {
                        ui.overlay.set(Some(Overlay::DeskMat));
                    })),
            )
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        view()
            .flex_col()
            .justify_between()
            .min_h(px(116.0))
            .px(px(15.0))
            .py(px(13.0))
            .rounded(px(18.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .shadow([card_shadow()])
            .opacity(move || if paused.get() { 0.62_f32 } else { 1.0_f32 })
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(bento_icon_box(UiIcon::CrossScreen, false, false, p))
                            .child(
                                text("共享键鼠")
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(ios_switch(
                        Some(SharedString::from("开关共享键鼠")),
                        || false,
                        true,
                        false,
                        |_| {},
                        p,
                    )),
            )
            .child(
                view()
                    .h(px(54.0))
                    .mt(px(6.0))
                    .rounded(px(12.0))
                    .bg(rgb(0xf1f3f7).to_packed())
                    .border_1()
                    .border_color(Color::rgba(15, 23, 42, 16))
                    .items_center()
                    .justify_center()
                    .child(
                        text("Windows 桌面端支持多屏键鼠共享")
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .mt(px(6.0))
                    .child(
                        text("当前平台暂未启用")
                            .text_size(px(11.0))
                            .text_color(p.text_3),
                    )
                    .child(bento_footer_link("编排屏幕 ›", p, move || {
                        ui.overlay.set(Some(Overlay::DeskMat));
                    })),
            )
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, PartialEq)]
struct MiniTopoHost {
    id: String,
    label: String,
    is_local: bool,
    is_target: bool,
    group_rect: DeskRect,
    monitors: Vec<DeskRect>,
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, PartialEq)]
struct MiniTopoModel {
    hosts: Vec<MiniTopoHost>,
    seams: Vec<DeskRect>,
    bounds: DeskRect,
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn mini_topology_preview(ui: Ui, active_on: Memo<bool>, p: UiPalette) -> AnyElement {
    let model = computed(move || {
        ui.state.with(|s| {
            let st = s.desktop_input.status();
            let local_id = s.devices.iter().find(|d| d.own).map(|d| d.id.clone());
            let mut hosts = Vec::new();
            let mut seams = Vec::new();
            let mut all_rects = Vec::new();

            if let Some(arrangement) = &st.arrangement {
                let placements = arrangement.placements();
                for pl in placements {
                    let phys: Vec<DeskRect> = pl.physical_monitors().collect();
                    let Some(group_rect) = DeskRect::bounds(&phys) else {
                        continue;
                    };
                    let id = pl.node.to_string();
                    let is_local = local_id.as_deref() == Some(id.as_str());
                    let is_target = st.controlling == Some(pl.node);
                    let label = if is_local {
                        "本机".to_owned()
                    } else {
                        crate::peer_label(&s.devices, &id)
                    };
                    all_rects.push(group_rect);
                    hosts.push(MiniTopoHost {
                        id,
                        label,
                        is_local,
                        is_target,
                        group_rect,
                        monitors: phys,
                    });
                }
                for (i, a) in placements.iter().enumerate() {
                    for b in &placements[i + 1..] {
                        seams.extend(a.shared_edges(b));
                    }
                }
            } else if let Some(lid) = local_id.as_deref()
                && let Ok(vk) = lid.parse()
                && let Some(monitors) = st.display_sizes.get(&vk)
                && let Some(group_rect) = DeskRect::bounds(monitors)
            {
                all_rects.push(group_rect);
                hosts.push(MiniTopoHost {
                    id: lid.to_owned(),
                    label: "本机".to_owned(),
                    is_local: true,
                    is_target: false,
                    group_rect,
                    monitors: monitors.clone(),
                });
            }

            let bounds = DeskRect::bounds(&all_rects)?;
            Some(MiniTopoModel {
                hosts,
                seams,
                bounds,
            })
        })
    });

    let box_width = signal(240.0_f32);

    button()
        .accessibility_label(Some(SharedString::from("点击展开多屏刚体桌垫")))
        .w_full()
        .h(px(54.0))
        .mt(px(6.0))
        .rounded(px(12.0))
        .bg(rgb(0xf1f3f7).to_packed())
        .border_1()
        .border_color(Color::rgba(15, 23, 42, 16))
        .shadow([BoxShadow {
            inset: true,
            offset_y: px(1.0),
            blur: px(4.0),
            color: Color::rgba(15, 23, 42, 14),
            ..BoxShadow::default()
        }])
        .hover(|s| {
            s.bg(rgb(0xeef4fd).to_packed())
                .border_color(Color::rgba(0, 122, 255, 72))
        })
        .overflow_hidden()
        .relative()
        .items_center()
        .justify_center()
        .on_layout(move |b: &Bounds<Points>| {
            if b.size.width.0 >= 40.0 && (box_width.get_untracked() - b.size.width.0).abs() > 1.0 {
                box_width.set(b.size.width.0);
            }
        })
        .on_press(move || ui.overlay.set(Some(Overlay::DeskMat)))
        .child(dynamic(move || {
            let Some(m) = model.get() else {
                return text("点击编排屏幕布局")
                    .text_size(px(11.5))
                    .text_color(p.text_3)
                    .into_element();
            };
            let on = active_on.get();
            let cw = box_width.get().max(120.0);
            let ch = 54.0_f32;
            let bw = (m.bounds.right - m.bounds.left).max(1) as f32;
            let bh = (m.bounds.bottom - m.bounds.top).max(1) as f32;
            // Leave room at bottom for compact host labels
            let usable_w = (cw - 24.0).max(40.0);
            let usable_h = 30.0_f32;
            let scale = (usable_w / bw).min(usable_h / bh);
            let origin_x = (cw - bw * scale) * 0.5;
            let origin_y = 6.0 + (usable_h - bh * scale) * 0.5;

            let mut stage = view()
                .w_full()
                .h_full()
                .relative()
                .pointer_events(PointerEvents::None);

            for host in &m.hosts {
                let gx = origin_x + (host.group_rect.left - m.bounds.left) as f32 * scale;
                let gy = origin_y + (host.group_rect.top - m.bounds.top) as f32 * scale;
                let gw = ((host.group_rect.right - host.group_rect.left) as f32 * scale).max(12.0);
                let gh = ((host.group_rect.bottom - host.group_rect.top) as f32 * scale).max(8.0);

                // Subtle host group outer halo
                let grp_bg = if !on {
                    Color::rgba(0, 0, 0, 8)
                } else if host.is_local {
                    Color::rgba(0, 122, 255, 26)
                } else {
                    Color::rgba(255, 255, 255, 195)
                };
                let grp_border = if !on {
                    Color::rgba(0, 0, 0, 16)
                } else if host.is_target {
                    p.accent
                } else if host.is_local {
                    Color::rgba(0, 122, 255, 86)
                } else {
                    Color::rgba(15, 23, 42, 22)
                };

                stage = stage.child(
                    view()
                        .absolute()
                        .left(px(gx - 2.0))
                        .top(px(gy - 2.0))
                        .w(px(gw + 4.0))
                        .h(px(gh + 4.0))
                        .rounded(px(5.0))
                        .bg(grp_bg)
                        .border_1()
                        .border_color(grp_border),
                );

                let (c1, c2, c3) = wallpaper_palette(&host.id);
                let mon_border = if !on {
                    rgb(0xb8bfc9).to_packed()
                } else if host.is_target {
                    p.accent
                } else if host.is_local {
                    rgb(0x1d4f91).to_packed()
                } else {
                    rgb(0x262b36).to_packed()
                };

                for (mi, mon) in host.monitors.iter().enumerate() {
                    let mx = origin_x + (mon.left - m.bounds.left) as f32 * scale;
                    let my = origin_y + (mon.top - m.bounds.top) as f32 * scale;
                    let mw = ((mon.right - mon.left) as f32 * scale).max(10.0);
                    let mh = ((mon.bottom - mon.top) as f32 * scale).max(8.0);
                    let mut screen = view()
                        .absolute()
                        .left(px(mx))
                        .top(px(my))
                        .w(px(mw))
                        .h(px(mh))
                        .rounded(px(3.5))
                        .border_1()
                        .border_color(mon_border)
                        .overflow_hidden();
                    if on {
                        screen = screen
                            .bg_linear_to_br()
                            .gradient_from(c1)
                            .gradient_via(c2)
                            .gradient_to(c3)
                            .child(
                                view()
                                    .absolute()
                                    .left(px(mw * 0.16))
                                    .top(px(mh * 0.24))
                                    .w(px((mw * 0.68).max(3.0)))
                                    .h(px((mh * 0.44).max(2.0)))
                                    .rounded(px(1.5))
                                    .bg(Color::rgba(255, 255, 255, 48)),
                            );
                        if host.is_target && mi == 0 {
                            screen = screen.child(
                                view()
                                    .absolute()
                                    .left(px((mw * 0.62).max(2.0)))
                                    .top(px((mh * 0.26).max(2.0)))
                                    .size(px(6.0))
                                    .rounded_full()
                                    .bg(Color::rgba(255, 255, 255, 255))
                                    .border_2()
                                    .border_color(p.accent),
                            );
                        }
                    } else {
                        screen = screen.bg(rgb(0xd5dae2).to_packed());
                    }
                    stage = stage.child(screen);
                }

                // Host label below monitor group
                let label_w = (gw + 22.0).max(40.0);
                stage = stage.child(
                    view()
                        .absolute()
                        .left(px(gx + gw * 0.5 - label_w * 0.5))
                        .top(px((gy + gh + 3.0).min(ch - 13.0)))
                        .w(px(label_w))
                        .items_center()
                        .child(
                            text(host.label.clone())
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if !on {
                                    p.text_3
                                } else if host.is_local || host.is_target {
                                    p.accent
                                } else {
                                    p.text_2
                                })
                                .truncate(),
                        ),
                );
            }

            // Glowing blue shared-edge seams when active
            if on {
                for seam in &m.seams {
                    let sx = origin_x + (seam.left - m.bounds.left) as f32 * scale;
                    let sy = origin_y + (seam.top - m.bounds.top) as f32 * scale;
                    let sw = ((seam.right - seam.left) as f32 * scale).max(2.5);
                    let sh = ((seam.bottom - seam.top) as f32 * scale).max(2.5);
                    stage = stage
                        .child(
                            view()
                                .absolute()
                                .left(px(sx - 2.0))
                                .top(px(sy - 2.0))
                                .w(px(sw + 4.0))
                                .h(px(sh + 4.0))
                                .rounded_full()
                                .bg(Color::rgba(0, 122, 255, 70)),
                        )
                        .child(
                            view()
                                .absolute()
                                .left(px(sx - 0.5))
                                .top(px(sy - 0.5))
                                .w(px(sw + 1.0))
                                .h(px(sh + 1.0))
                                .rounded_full()
                                .bg(p.accent),
                        );
                }
            }

            stage.into_element()
        }))
        .into_element()
}

fn clipboard_tile(ui: Ui, paused: Memo<bool>, p: UiPalette) -> View {
    let clip = computed(move || {
        ui.state.with(|s| {
            s.clipboard
                .as_ref()
                .map(|c| (true, c.enabled(), c.allowed_count()))
                .unwrap_or((false, false, 0))
        })
    });
    let active_blue = computed(move || !paused.get() && clip.with(|v| v.1));

    view()
        .flex_col()
        .justify_between()
        .min_h(px(116.0))
        .px(px(15.0))
        .py(px(13.0))
        .rounded(px(18.0))
        .bg(move || {
            if active_blue.get() {
                rgb(0xedf5ff).to_packed()
            } else {
                p.bg_card
            }
        })
        .border_1()
        .border_color(move || {
            if active_blue.get() {
                Color::rgba(0, 122, 255, 56)
            } else {
                p.border
            }
        })
        .shadow([card_shadow()])
        .opacity(move || if paused.get() { 0.62_f32 } else { 1.0_f32 })
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    button()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .bg(Color::TRANSPARENT)
                        .on_press(move || ui.overlay.set(Some(Overlay::ClipboardOpts)))
                        .child(dynamic(move || {
                            bento_icon_box(UiIcon::Clipboard, active_blue.get(), false, p)
                        }))
                        .child(
                            text("通用剪贴板")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(dynamic(move || {
                    let (present, _, _) = clip.get();
                    let disabled = paused.get() || !present;
                    ios_switch(
                        Some(SharedString::from("开关通用剪贴板")),
                        move || active_blue.get(),
                        disabled,
                        true,
                        move |next| ui.send(Action::ClipboardEnabled(next)),
                        p,
                    )
                })),
        )
        .child(
            button()
                .w_full()
                .items_start()
                .bg(Color::TRANSPARENT)
                .mt(px(8.0))
                .on_press(move || ui.overlay.set(Some(Overlay::ClipboardOpts)))
                .child(
                    text(move || {
                        if paused.get() {
                            return "同步已暂停".to_owned();
                        }
                        let (present, enabled, allowed) = clip.get();
                        if !present {
                            "剪贴板状态暂不可用".to_owned()
                        } else if enabled {
                            if allowed > 0 {
                                format!("已开启 · {allowed} 台设备双向互通")
                            } else {
                                "已开启 · 尚未放行对端设备".to_owned()
                            }
                        } else {
                            "已关闭 · 轻点右上角开启".to_owned()
                        }
                    })
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || {
                        if active_blue.get() {
                            rgb(0x005ec4).to_packed()
                        } else {
                            p.text_2
                        }
                    }),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .mt(px(8.0))
                .child(
                    text(move || {
                        if active_blue.get() {
                            "文本、HTML、PNG 与文件接力"
                        } else {
                            "可按设备设置剪贴板接力权限"
                        }
                    })
                    .text_size(px(11.0))
                    .text_color(p.text_3)
                    .truncate()
                    .flex_1(),
                )
                .child(bento_footer_link("选项 ›", p, move || {
                    ui.overlay.set(Some(Overlay::ClipboardOpts));
                })),
        )
}

fn notifications_tile(ui: Ui, paused: Memo<bool>, p: UiPalette) -> View {
    let active = computed(move || ui.state.with(crate::notifications_v3::active));
    let notif_on =
        computed(move || !paused.get() && active.get() && !ui.notifications.suspended.get());
    let unread = computed(move || ui.notification_badge_count());
    let mute_tick = signal(0u64);
    nsh_core::element::set_interval(std::time::Duration::from_secs(30), move || {
        mute_tick.update(|n| *n = n.wrapping_add(1));
    });

    view()
        .flex_col()
        .justify_between()
        .min_h(px(116.0))
        .px(px(15.0))
        .py(px(13.0))
        .rounded(px(18.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .shadow([card_shadow()])
        .opacity(move || if paused.get() { 0.62_f32 } else { 1.0_f32 })
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    button()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .bg(Color::TRANSPARENT)
                        .on_press(move || {
                            ui.overlay
                                .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
                        })
                        .child(dynamic(move || {
                            bento_icon_box(UiIcon::Bell, notif_on.get(), true, p)
                        }))
                        .child(
                            text("跨设备通知")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(dynamic(move || {
                    let disabled = paused.get() || !active.get();
                    ios_switch(
                        Some(SharedString::from("开关跨设备通知")),
                        move || notif_on.get(),
                        disabled,
                        false,
                        move |next| {
                            if next {
                                ui.notifications.suspended.set(false);
                                ui.refresh_notifications(None);
                            } else {
                                ui.suspend_notifications();
                            }
                        },
                        p,
                    )
                })),
        )
        .child(
            button()
                .w_full()
                .items_start()
                .bg(Color::TRANSPARENT)
                .mt(px(8.0))
                .on_press(move || {
                    ui.overlay
                        .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
                })
                .child(
                    text(move || {
                        if paused.get() {
                            return "同步已暂停 · 恢复后自动续连".to_owned();
                        }
                        if !active.get() {
                            return "待联机 · 上线后自动就绪".to_owned();
                        }
                        if ui.notifications.suspended.get() {
                            return "已关闭 · 轻点右上角恢复接收".to_owned();
                        }
                        let _ = mute_tick.get();
                        if ui.is_muted_now() {
                            let mins = ui.muted_remaining_minutes();
                            return format!("静音中 · 剩余 {mins} 分钟");
                        }
                        let preview = preview_policy_label(ui.notifications.preview.get());
                        let count = unread.get();
                        if count > 0 {
                            format!("{count} 条待处理通知 · {preview}")
                        } else {
                            format!("接收通道已就绪 · {preview}")
                        }
                    })
                    .text_size(px(12.0))
                    .text_color(p.text_2),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .mt(px(8.0))
                .child(
                    text(move || {
                        if notif_on.get() {
                            "支持快捷回复与双向清除"
                        } else {
                            "点击右侧调整通知方式"
                        }
                    })
                    .text_size(px(11.0))
                    .text_color(p.text_3)
                    .truncate()
                    .flex_1(),
                )
                .child(bento_footer_link("选项 ›", p, move || {
                    ui.overlay
                        .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
                })),
        )
}

fn screen_thumb_view(
    w: f32,
    h: f32,
    label: String,
    palette: (Color, Color, Color),
    hovered: bool,
    p: UiPalette,
) -> View {
    let (c1, c2, c3) = palette;
    view()
        .relative()
        .w(px(w))
        .h(px(h))
        .p(px(6.0))
        .rounded(px(9.0))
        .border(px(2.5))
        .border_color(if hovered {
            p.accent
        } else {
            rgb(0x262b36).to_packed()
        })
        .bg_linear_to_br()
        .gradient_from(c1)
        .gradient_via(c2)
        .gradient_to(c3)
        .shadow([BoxShadow {
            offset_y: px(6.0),
            blur: px(16.0),
            color: if hovered {
                Color::rgba(0, 122, 255, 62)
            } else {
                Color::rgba(15, 23, 42, 38)
            },
            ..BoxShadow::default()
        }])
        .flex_col()
        .justify_between()
        .overflow_hidden()
        .pointer_events(PointerEvents::None)
        // Mini window decoration
        .child(
            view()
                .w(relative(0.72))
                .h(relative(0.46))
                .p(px(4.0))
                .gap(px(3.0))
                .rounded(px(4.0))
                .bg(Color::rgba(255, 255, 255, 42))
                .border_1()
                .border_color(Color::rgba(255, 255, 255, 48))
                .child(
                    view()
                        .w(relative(0.45))
                        .h(px(3.0))
                        .rounded(px(2.0))
                        .bg(Color::rgba(255, 255, 255, 130)),
                )
                .child(
                    view()
                        .w(relative(0.82))
                        .h(px(2.5))
                        .rounded(px(2.0))
                        .bg(Color::rgba(255, 255, 255, 72)),
                )
                .child(
                    view()
                        .w(relative(0.58))
                        .h(px(2.5))
                        .rounded(px(2.0))
                        .bg(Color::rgba(255, 255, 255, 72)),
                ),
        )
        // Screen label pill
        .child(
            view()
                .self_start()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(5.0))
                .bg(Color::rgba(15, 23, 42, 174))
                .child(
                    text(label)
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Color::rgba(255, 255, 255, 255)),
                ),
        )
        // Hover blue wash + centered pill
        .child(when(
            move || hovered,
            move || {
                view()
                    .absolute()
                    .inset_0()
                    .bg(Color::rgba(0, 122, 255, 48))
                    .items_center()
                    .justify_center()
                    .child(
                        view()
                            .px(px(9.0))
                            .py(px(4.0))
                            .rounded_full()
                            .bg(Color::rgba(255, 255, 255, 255))
                            .shadow([BoxShadow {
                                offset_y: px(4.0),
                                blur: px(12.0),
                                color: Color::rgba(0, 0, 0, 46),
                                ..BoxShadow::default()
                            }])
                            .child(
                                text("进入画面")
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.accent),
                            ),
                    )
            },
        ))
}

fn hardware_device_card(ui: Ui, row: ReadSignal<RemoteDeviceCard>, p: UiPalette) -> AnyElement {
    let initial = row.get_untracked();
    let id = initial.device.id.clone();
    let drag_over = signal(false);
    let stage_hovered = signal(false);
    let hovered_display = signal(None::<usize>);

    let id_stage = id.clone();
    let id_stream = id.clone();
    let id_files = id.clone();
    let id_more = id.clone();
    let id_drop = id.clone();

    let palette = wallpaper_palette(&id);

    // Determine whether KVM cursor is currently on this peer
    let kvm_here = computed(move || {
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        {
            let Ok(vk) = id_stage.parse() else {
                return false;
            };
            ui.state
                .with(|s| s.desktop_input.status().controlling == Some(vk))
        }
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        {
            let _ = &id_stage;
            false
        }
    });

    // Display geometry thumbnails from real display_sizes (fallback to single 16:10 screen)
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    let screens: Memo<Vec<(f32, f32, String)>> = {
        let peer_str = id.clone();
        computed(move || {
            ui.state.with(|s| {
                let raw = peer_str
                    .parse()
                    .ok()
                    .and_then(|vk| s.desktop_input.status().display_sizes.get(&vk))
                    .cloned()
                    .unwrap_or_default();
                if raw.is_empty() {
                    return vec![(168.0, 104.0, "主屏".to_owned())];
                }
                raw.iter()
                    .take(3)
                    .enumerate()
                    .map(|(idx, r)| {
                        let rw = (r.right - r.left).max(1) as f32;
                        let rh = (r.bottom - r.top).max(1) as f32;
                        let portrait = rh > rw;
                        let (w, h) = if raw.len() == 1 {
                            if portrait {
                                (74.0, 114.0)
                            } else {
                                (168.0, 104.0)
                            }
                        } else if portrait {
                            (64.0, 106.0)
                        } else if idx == 0 {
                            (132.0, 84.0)
                        } else {
                            (110.0, 72.0)
                        };
                        let label = if raw.len() == 1 {
                            format!("{}×{}", r.right - r.left, r.bottom - r.top)
                        } else if idx == 0 {
                            "主屏".to_owned()
                        } else {
                            format!("屏 {}", idx + 1)
                        };
                        (w, h, label)
                    })
                    .collect()
            })
        })
    };
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    let screens: Memo<Vec<(f32, f32, String)>> =
        computed(move || vec![(168.0, 104.0, "主屏".to_owned())]);

    let can_stream_sig = computed(move || row.with(|r| r.can_stream));

    // 156px Hardware Stage (1-click direct Parsec desktop stream; per-display buttons when multi-screen)
    let stage = view()
        .w_full()
        .h(px(156.0))
        .rounded(px(14.0))
        .bg(rgb(0xf4f5f8).to_packed())
        .border_1()
        .border_color(Color::rgba(0, 0, 0, 12))
        .relative()
        .overflow_hidden()
        .child(dynamic(move || {
            let list = screens.get();
            if list.len() <= 1 {
                let (w, h, label) = list
                    .into_iter()
                    .next()
                    .unwrap_or((168.0, 104.0, "主屏".to_owned()));
                let id_single = id_stream.clone();
                button()
                    .accessibility_label(move || {
                        let n = row.with(|r| device_label(&r.device));
                        Some(SharedString::from(format!("进入 {n} 桌面画面")))
                    })
                    .w_full()
                    .h_full()
                    .px(px(12.0))
                    .py(px(14.0))
                    .bg(Color::TRANSPARENT)
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .disabled(move || !can_stream_sig.get())
                    .on_mouse_enter(move |_: &MouseEvent| stage_hovered.set(true))
                    .on_mouse_leave(move |_: &MouseEvent| stage_hovered.set(false))
                    .on_press(move || {
                        if can_stream_sig.get_untracked() {
                            open_desktop_stream(ui, id_single.clone(), None);
                        }
                    })
                    .child(dynamic(move || {
                        let hovered = stage_hovered.get() && can_stream_sig.get();
                        screen_thumb_view(w, h, label.clone(), palette, hovered, p)
                    }))
                    .into_element()
            } else {
                let mut thumbs = view()
                    .w_full()
                    .h_full()
                    .px(px(12.0))
                    .py(px(14.0))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0));
                for (idx, (w, h, label)) in list.into_iter().enumerate() {
                    let id_disp = id_stream.clone();
                    let a11y_label = label.clone();
                    let thumb_label = label;
                    thumbs = thumbs.child(
                        button()
                            .accessibility_label(move || {
                                let n = row.with(|r| device_label(&r.device));
                                Some(SharedString::from(format!(
                                    "进入 {n} {a11y_label} 桌面画面"
                                )))
                            })
                            .w(px(w))
                            .h(px(h))
                            .p(px(0.0))
                            .rounded(px(9.0))
                            .bg(Color::TRANSPARENT)
                            .disabled(move || !can_stream_sig.get())
                            .on_mouse_enter(move |_: &MouseEvent| hovered_display.set(Some(idx)))
                            .on_mouse_leave(move |_: &MouseEvent| {
                                if hovered_display.get_untracked() == Some(idx) {
                                    hovered_display.set(None);
                                }
                            })
                            .on_press(move || {
                                if can_stream_sig.get_untracked() {
                                    open_desktop_stream(ui, id_disp.clone(), Some(idx));
                                }
                            })
                            .child(dynamic(move || {
                                let hovered =
                                    hovered_display.get() == Some(idx) && can_stream_sig.get();
                                screen_thumb_view(
                                    w,
                                    h,
                                    thumb_label.clone(),
                                    palette,
                                    hovered,
                                    p,
                                )
                            })),
                    );
                }
                thumbs.into_element()
            }
        }))
        .child(when(kvm_here, move || {
            view()
                .absolute()
                .top(px(8.0))
                .right(px(8.0))
                .px(px(8.0))
                .py(px(3.0))
                .rounded_full()
                .bg(Color::rgba(255, 255, 255, 255))
                .border_1()
                .border_color(Color::rgba(0, 122, 255, 56))
                .pointer_events(PointerEvents::None)
                .child(
                    text("鼠标当前在此屏")
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
        }));

    // Meta info section (below stage)
    let meta = view()
        .flex_col()
        .gap(px(3.0))
        .min_w(px(0.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .min_w(px(0.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(p.green))
                        .child(
                            text(move || row.with(|r| device_label(&r.device)))
                                .text_size(px(15.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text_1)
                                .truncate(),
                        ),
                )
                .child(mesh_ip_pill(ui, row, p)),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .min_h(px(18.0))
                .child(
                    text(move || row.with(|r| r.path_label.clone()))
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                )
                .child(when(
                    move || row.with(|r| r.kvm_disabled),
                    move || exception_chip("键鼠已关闭", p),
                ))
                .child(when(
                    move || row.with(|r| r.clip_disabled),
                    move || exception_chip("剪贴板已关闭", p),
                ))
                .child(when(
                    move || row.with(|r| !r.can_stream),
                    move || exception_chip("桌面未开放", p),
                )),
        );

    // Bottom Actions Row: full-width `[↑ 发文件]` + optional Dev `[终端]` + `[•••]`
    let actions = view()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("发文件")))
                .flex_1()
                .h(px(36.0))
                .px(px(12.0))
                .rounded(px(11.0))
                .bg(p.bg_subtle)
                .items_center()
                .justify_center()
                .hover(|s| s.bg(p.accent_soft).text_color(p.accent))
                .on_press(move || {
                    ui.overlay.set(Some(Overlay::SendFile {
                        peer: Some(id_files.clone()),
                    }));
                })
                .child(
                    text("↑ 发文件")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                ),
        )
        .child(dev_terminal_shortcut(ui, row, 36.0, p))
        .child(
            button()
                .accessibility_label(Some(SharedString::from("单机选项")))
                .size(px(36.0))
                .flex_shrink_0()
                .rounded(px(11.0))
                .bg(p.bg_subtle)
                .items_center()
                .justify_center()
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.overlay.set(Some(Overlay::DeviceSheet {
                        id: id_more.clone(),
                        governance: false,
                    }));
                })
                .child(
                    text("•••")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text_2),
                ),
        );

    let card_view = view()
        .relative()
        .flex_col()
        .gap(px(13.0))
        .p(px(14.0))
        .rounded(px(22.0))
        .bg(move || if drag_over.get() { p.green_soft } else { p.bg_card })
        .border_1()
        .border_color(move || if drag_over.get() { p.green } else { p.border })
        .shadow([card_shadow()])
        .child(stage)
        .child(meta)
        .child(actions)
        .child(when(drag_over, move || {
            view()
                .absolute()
                .top(px(6.0))
                .right(px(6.0))
                .bottom(px(6.0))
                .left(px(6.0))
                .rounded(px(17.0))
                .border_2()
                .border_dashed()
                .border_color(p.green)
                .bg(Color::rgba(236, 250, 240, 242))
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.0))
                .pointer_events(PointerEvents::None)
                .child(
                    text("↓")
                        .text_size(px(18.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.green_ink),
                )
                .child(
                    text(move || format!("松手发给 {}", row.with(|r| device_label(&r.device))))
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.green_ink),
                )
        }));

    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    let card_view = card_view
        .on_file_drag_enter(move |_: &FileDragEvent| drag_over.set(true))
        .on_file_drag_leave(move || drag_over.set(false))
        .on_file_drop(move |event: &FileDropEvent| {
            drag_over.set(false);
            let name = row.with_untracked(|r| device_label(&r.device));
            handle_card_file_drop(ui, id_drop.clone(), name, event);
        });
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    let _ = id_drop;

    card_view.into_element()
}

fn headless_device_bar(ui: Ui, row: ReadSignal<RemoteDeviceCard>, p: UiPalette) -> AnyElement {
    let id = row.with_untracked(|r| r.device.id.clone());
    let id_files = id.clone();
    let id_more = id.clone();
    let id_drop = id.clone();
    let drag_over = signal(false);

    let bar = view()
        .relative()
        .min_h(px(60.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(18.0))
        .bg(move || if drag_over.get() { p.green_soft } else { p.bg_card })
        .border_1()
        .border_color(move || if drag_over.get() { p.green } else { p.border })
        .shadow([card_shadow()])
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(11.0))
                .flex_1()
                .min_w(px(180.0))
                .child(
                    view()
                        .size(px(36.0))
                        .flex_shrink_0()
                        .rounded(px(10.0))
                        .bg(p.bg_subtle)
                        .items_center()
                        .justify_center()
                        .child(icon_view(UiIcon::Server, 18.0, p.text_2)),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(7.0))
                                .child(
                                    view()
                                        .size(px(7.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(p.green),
                                )
                                .child(
                                    text(move || row.with(|r| device_label(&r.device)))
                                        .text_size(px(14.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(p.text_1)
                                        .truncate(),
                                )
                                .child(mesh_ip_pill(ui, row, p)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    text(move || {
                                        let dev_on = ui.dev_lens_enabled.get();
                                        row.with(|r| {
                                            if dev_on && r.can_terminal {
                                                format!("无头服务器 · {} 个活跃会话", r.ws_count)
                                            } else {
                                                format!("无头服务器 · {}", r.path_label)
                                            }
                                        })
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                )
                                .child(dynamic(move || {
                                    let mesh_on = ui.mesh_lens_enabled.get();
                                    row.with(|r| {
                                        mesh_on.then(|| r.exit_route_label.clone()).flatten()
                                    })
                                    .map(|label| {
                                        button()
                                            .px(px(7.0))
                                            .py(px(1.5))
                                            .rounded_full()
                                            .bg(Color::rgba(88, 86, 214, 22))
                                            .hover(|s| s.bg(Color::rgba(88, 86, 214, 42)))
                                            .on_press(move || ui.navigate(Route::Mesh))
                                            .child(
                                                text(label)
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0x5856d6).to_packed()),
                                            )
                                    })
                                })),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("发文件")))
                        .h(px(34.0))
                        .px(px(12.0))
                        .rounded(px(11.0))
                        .bg(p.bg_subtle)
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(p.accent_soft))
                        .on_press(move || {
                            ui.overlay.set(Some(Overlay::SendFile {
                                peer: Some(id_files.clone()),
                            }));
                        })
                        .child(
                            text("↑ 发文件")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(dev_terminal_shortcut(ui, row, 34.0, p))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("单机选项")))
                        .size(px(34.0))
                        .flex_shrink_0()
                        .rounded(px(11.0))
                        .bg(p.bg_subtle)
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(p.bg_hover))
                        .on_press(move || {
                            ui.overlay.set(Some(Overlay::DeviceSheet {
                                id: id_more.clone(),
                                governance: false,
                            }));
                        })
                        .child(
                            text("•••")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text_2),
                        ),
                ),
        )
        .child(when(drag_over, move || {
            view()
                .absolute()
                .top(px(4.0))
                .right(px(4.0))
                .bottom(px(4.0))
                .left(px(4.0))
                .rounded(px(14.0))
                .border_2()
                .border_dashed()
                .border_color(p.green)
                .bg(Color::rgba(236, 250, 240, 242))
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .pointer_events(PointerEvents::None)
                .child(
                    text(move || format!("↓ 松手发给 {}", row.with(|r| device_label(&r.device))))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.green_ink),
                )
        }));

    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    let bar = bar
        .on_file_drag_enter(move |_: &FileDragEvent| drag_over.set(true))
        .on_file_drag_leave(move || drag_over.set(false))
        .on_file_drop(move |event: &FileDropEvent| {
            drag_over.set(false);
            let name = row.with_untracked(|r| device_label(&r.device));
            handle_card_file_drop(ui, id_drop.clone(), name, event);
        });
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    let _ = id_drop;

    bar.into_element()
}

fn offline_section(
    ui: Ui,
    offline: Memo<Vec<RemoteDeviceCard>>,
    expanded: Signal<bool>,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .gap(px(8.0))
        .child(
            button()
                .w_full()
                .px(px(15.0))
                .py(px(11.0))
                .rounded(px(14.0))
                .bg(Color::rgba(255, 255, 255, 196))
                .border_1()
                .border_color(p.border)
                .hover(|s| s.bg(p.bg_card))
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .on_press(move || expanded.update(|v| *v = !*v))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            view()
                                .size(px(7.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(p.dot_offline),
                        )
                        .child(
                            text(move || {
                                offline.with(|rows| {
                                    let count = rows.len();
                                    let names = rows
                                        .iter()
                                        .take(3)
                                        .map(|r| device_label(&r.device))
                                        .collect::<Vec<_>>()
                                        .join("、");
                                    if count > 3 {
                                        format!("当前离线 ({count} 台) · {names} 等")
                                    } else if !names.is_empty() {
                                        format!("当前离线 ({count} 台) · {names}")
                                    } else {
                                        format!("当前离线 ({count} 台)")
                                    }
                                })
                            })
                            .text_size(px(12.5))
                            .text_color(p.text_2)
                            .truncate(),
                        ),
                )
                .child(
                    text(move || if expanded.get() { "▴" } else { "▾" })
                        .text_size(px(12.5))
                        .text_color(p.text_3),
                ),
        )
        .child(when(expanded, move || {
            view().flex_col().gap(px(8.0)).child(each(
                offline,
                |row| row.device.id.clone(),
                move |row, _| offline_device_row(ui, row, p),
            ))
        }))
}

fn offline_device_row(ui: Ui, row: ReadSignal<RemoteDeviceCard>, p: UiPalette) -> AnyElement {
    let id = row.with_untracked(|r| r.device.id.clone());
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(15.0))
        .py(px(11.0))
        .rounded(px(14.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    view()
                        .size(px(7.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(p.dot_offline),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(1.0))
                        .min_w(px(0.0))
                        .child(
                            text(move || row.with(|r| device_label(&r.device)))
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_2)
                                .truncate(),
                        )
                        .child(
                            text("离线")
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                        ),
                ),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from("单机选项")))
                .h(px(30.0))
                .px(px(10.0))
                .rounded(px(9.0))
                .bg(p.bg_subtle)
                .items_center()
                .justify_center()
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.overlay.set(Some(Overlay::DeviceSheet {
                        id: id.clone(),
                        governance: false,
                    }));
                })
                .child(
                    text("选项 ›")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                ),
        )
        .into_element()
}

fn mesh_ip_pill(ui: Ui, row: ReadSignal<RemoteDeviceCard>, p: UiPalette) -> AnyElement {
    dynamic(move || {
        if !ui.mesh_lens_enabled.get() {
            return None;
        }
        let (conflict, ip) = row.with(|r| (r.mesh_conflict, r.mesh_ip.clone()));
        if conflict {
            return Some(
                button()
                    .accessibility_label(Some(SharedString::from("虚拟 IP 冲突，点击前往私网修复")))
                    .h(px(20.0))
                    .px(px(7.0))
                    .rounded_full()
                    .bg(p.amber_soft)
                    .border_1()
                    .border_color(p.amber_border)
                    .items_center()
                    .justify_center()
                    .on_press(move || ui.navigate(Route::Mesh))
                    .child(
                        text("IP 冲突")
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.amber_ink),
                    )
                    .into_element(),
            );
        }
        ip.map(|ip_val| {
            let ip_copy = ip_val.clone();
            button()
                .accessibility_label(Some(SharedString::from(format!("复制私网地址 {ip_val}"))))
                .h(px(20.0))
                .px(px(7.0))
                .rounded_full()
                .bg(p.bg_subtle)
                .border_1()
                .border_color(Color::rgba(0, 0, 0, 14))
                .hover(|s| s.bg(p.accent_soft).border_color(p.accent_border))
                .items_center()
                .justify_center()
                .on_press(move || {
                    set_clipboard(ip_copy.clone());
                    ui.show_toast(format!("已复制私网地址 {}", ip_copy));
                })
                .child(
                    text(ip_val)
                        .font_family("Consolas, monospace")
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_2),
                )
                .into_element()
        })
    })
    .into_element()
}

fn dev_terminal_shortcut(
    ui: Ui,
    row: ReadSignal<RemoteDeviceCard>,
    height: f32,
    p: UiPalette,
) -> AnyElement {
    dynamic(move || {
        let show = ui.dev_lens_enabled.get() && row.with(|r| r.can_terminal);
        show.then(|| {
            let (target, ws_count, top_ws) =
                row.with(|r| (device_label(&r.device), r.ws_count, r.top_ws.clone()));
            let label = if ws_count > 0 {
                format!("终端 ·{ws_count}")
            } else {
                "终端".to_owned()
            };
            button()
                .accessibility_label(Some(SharedString::from(format!("打开 {target} 终端"))))
                .h(px(height))
                .px(px(11.0))
                .flex_shrink_0()
                .rounded(px(11.0))
                .bg(p.bg_subtle)
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .hover(|s| s.bg(p.accent_soft))
                .on_press(move || {
                    let pref = ui.preferred_terminal.get_untracked();
                    match terminal_launch::launch_or_copy(&target, top_ws.as_deref(), &pref) {
                        LaunchOutcome::Launched(c) => ui.show_toast(format!("已打开终端：{c}")),
                        LaunchOutcome::Copied(c) => ui.show_toast(format!("已复制命令：{c}")),
                        LaunchOutcome::Failed(m) => ui.show_toast(m),
                    }
                })
                .child(icon_view(UiIcon::Terminal, 13.0, p.text_2))
                .child(
                    text(label)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
        })
    })
    .into_element()
}

fn exception_chip(label: &'static str, p: UiPalette) -> View {
    view()
        .px(px(7.0))
        .py(px(1.5))
        .rounded_full()
        .bg(p.bg_subtle)
        .child(
            text(label)
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_2),
        )
}

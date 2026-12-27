//! Scheme E2 Daily Lens:
//! - Conditional priority ribbons: pending join approval (full grouped NodeId + approve/reject)
//!   and network-paused amber ribbon (click to resume); inbound file offers live exclusively in Live Pill
//! - Homogeneous white daily collaboration cards (5 on desktop, 4 on Android without KVM) with
//!   width × count × height-density adaptation and hide/recall lifecycle (zero section headers)
//! - Apple Home Hardware Gallery of remote online desktop devices (untouched)

use std::rc::Rc;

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

use crate::{
    AddDeviceSheetPage, NotifSheetPage, Overlay, Route, SettingsSheetPage, Ui,
    diag_slots::{self, CapabilityFault, PeerHealthTone},
    node::{Action, Device, PendingRequest, Snapshot},
    terminal_launch::{self, LaunchOutcome},
    theme_v4::PlatformSkin,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, UiPalette, action_button_sm, empty_state, grouped_node_id, ios_switch,
    },
};

#[derive(Clone, PartialEq)]
struct RemoteDeviceCard {
    device: Device,
    connected: bool,
    mesh_ip: Option<String>,
    mesh_conflict: bool,
    exit_route_label: Option<String>,
    can_terminal: bool,
    can_stream: bool,
    is_headless: bool,
    kvm_denied: bool,
    stream_denied: bool,
    clip_denied: bool,
    files_denied: bool,
    notif_denied: bool,
    ws_count: usize,
    top_ws: Option<String>,
}

fn card_shadow(dark: bool) -> BoxShadow {
    BoxShadow {
        offset_y: px(2.0),
        blur: px(10.0),
        color: if dark {
            Color::rgba(0, 0, 0, 72)
        } else {
            Color::rgba(15, 23, 42, 14)
        },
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

fn peer_local_service_denied(snapshot: &Snapshot, device: &Device, service: AclService) -> bool {
    let Ok(node_id) = device.id.parse::<NodeId>() else {
        return false;
    };
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == service))
        .is_some_and(|row| row.peer_rules.get(&node_id) == Some(&false))
}

fn local_service_denied_count(snapshot: &Snapshot, service: AclService) -> usize {
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == service))
        .map(|row| row.peer_rules.values().filter(|&&allowed| !allowed).count())
        .unwrap_or(0)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DailyCardDensity {
    DesktopSpacious,
    DesktopCompact,
    MobileCompact,
}

impl DailyCardDensity {
    fn min_h(self) -> f32 {
        match self {
            Self::DesktopSpacious => 76.0,
            Self::DesktopCompact => 58.0,
            Self::MobileCompact => 54.0,
        }
    }

    fn px_pad(self) -> f32 {
        match self {
            Self::DesktopSpacious => 14.0,
            Self::DesktopCompact | Self::MobileCompact => 12.0,
        }
    }

    fn py_pad(self) -> f32 {
        match self {
            Self::DesktopSpacious => 11.0,
            Self::DesktopCompact => 8.0,
            Self::MobileCompact => 7.0,
        }
    }

    fn row_gap(self) -> f32 {
        match self {
            Self::DesktopSpacious => 8.0,
            Self::DesktopCompact => 4.0,
            Self::MobileCompact => 3.0,
        }
    }

    fn icon_box(self) -> f32 {
        match self {
            Self::DesktopSpacious => 26.0,
            Self::DesktopCompact | Self::MobileCompact => 24.0,
        }
    }

    fn icon_size(self) -> f32 {
        match self {
            Self::DesktopSpacious => 14.0,
            Self::DesktopCompact | Self::MobileCompact => 13.0,
        }
    }
}

/// Pure width × visible-card-count grid column rule for daily white cards.
pub(crate) fn daily_grid_columns(width: f32, visible_count: usize) -> u16 {
    if visible_count == 0 || width < 560.0 {
        return 1;
    }
    if width < 760.0 {
        return visible_count.min(2) as u16;
    }
    if width < 900.0 {
        return match visible_count {
            5.. => 3,
            4 => 2,
            n => n as u16,
        };
    }
    if width < 1320.0 {
        return if visible_count >= 5 {
            3
        } else {
            visible_count as u16
        };
    }
    visible_count.min(5) as u16
}

/// Pure height-density rule with 20px hysteresis on desktop and mobile lock (`width < 560`).
pub(crate) fn next_compact_density(width: f32, height: f32, prev_compact: bool) -> bool {
    if width < 560.0 {
        return true;
    }
    if height < 740.0 {
        true
    } else if height >= 760.0 {
        false
    } else {
        prev_compact
    }
}

fn grid_columns_template(cols: u16) -> SharedString {
    match cols {
        5 => SharedString::from("1fr 1fr 1fr 1fr 1fr"),
        4 => SharedString::from("1fr 1fr 1fr 1fr"),
        3 => SharedString::from("1fr 1fr 1fr"),
        2 => SharedString::from("1fr 1fr"),
        _ => SharedString::from("1fr"),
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
                    let (_, connected, _) =
                        crate::devices_v3::device_connection(snapshot, device);
                    let vaddrs = crate::devices_v3::device_virtual_addresses(snapshot, device);
                    let mesh_conflict = vaddrs.as_ref().is_some_and(|a| a.conflict);
                    let mesh_ip = vaddrs.and_then(|a| a.ipv4.or(a.ipv6));
                    let exit_route_label = peer_exit_route_label(snapshot, device);
                    let can_terminal = peer_can_service(snapshot, device, AclService::Terminal);
                    let can_stream = peer_can_service(snapshot, device, AclService::DesktopStream);
                    let is_headless = peer_is_headless(snapshot, device);
                    let kvm_denied =
                        !is_headless && peer_local_service_denied(snapshot, device, AclService::DesktopInput);
                    let stream_denied =
                        !is_headless && peer_local_service_denied(snapshot, device, AclService::DesktopStream);
                    let clip_denied = peer_local_service_denied(snapshot, device, AclService::Clipboard);
                    let files_denied = peer_local_service_denied(snapshot, device, AclService::Files);
                    let notif_denied =
                        peer_local_service_denied(snapshot, device, AclService::Notifications);
                    let (ws_count, top_ws) = snapshot
                        .terminal_workspaces
                        .get(&device.id)
                        .map(|w| (w.workspaces.len(), w.workspaces.first().cloned()))
                        .unwrap_or((0, None));
                    RemoteDeviceCard {
                        device: device.clone(),
                        connected,
                        mesh_ip,
                        mesh_conflict,
                        exit_route_label,
                        can_terminal,
                        can_stream,
                        is_headless,
                        kvm_denied,
                        stream_denied,
                        clip_denied,
                        files_denied,
                        notif_denied,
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

    let visible_daily_cards = computed(move || {
        crate::daily_cards_for_platform()
            .iter()
            .copied()
            .filter(|&svc| !ui.is_daily_card_hidden(svc))
            .collect::<Vec<_>>()
    });
    let desktop_compact = signal({
        let w = ui.devices_home.width.get_untracked();
        let h = ui.devices_home.height.get_untracked();
        if w >= 560.0 {
            next_compact_density(w, h, false)
        } else {
            false
        }
    });
    #[cfg(not(target_os = "android"))]
    nsh_core::prelude::effect(move || {
        let w = ui.devices_home.width.get();
        if w < 560.0 {
            // Do not pollute desktop hysteresis state while temporarily narrow.
            return;
        }
        let h = ui.devices_home.height.get();
        let prev = desktop_compact.get_untracked();
        let next = next_compact_density(w, h, prev);
        if next != prev {
            desktop_compact.set(next);
        }
    });
    let card_density = computed(move || {
        #[cfg(target_os = "android")]
        {
            let _ = desktop_compact.get();
            DailyCardDensity::MobileCompact
        }
        #[cfg(not(target_os = "android"))]
        {
            let w = ui.devices_home.width.get();
            if w < 560.0 {
                DailyCardDensity::MobileCompact
            } else if desktop_compact.get() {
                DailyCardDensity::DesktopCompact
            } else {
                DailyCardDensity::DesktopSpacious
            }
        }
    });

    // Quantize layout geometry into a Memo so 1px window resizes never unmount cards or timers.
    let grid_layout = computed(move || {
        let cards = visible_daily_cards.get();
        let count = cards.len();
        let w = ui.devices_home.width.get();
        let cols = daily_grid_columns(w, count);
        let density = card_density.get();
        #[cfg(target_os = "android")]
        let single_desktop_cap = false;
        #[cfg(not(target_os = "android"))]
        let single_desktop_cap = count == 1 && w >= 560.0;
        (cards, cols, density, single_desktop_cap)
    });

    let dark = ui.is_dark();
    let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
    let continuity_bar = dynamic(move || {
        let skin = ui.skin();
        if skin != PlatformSkin::AppleDesktop {
            return Some(local_host_status_strip(ui, skin, paused, dark, p));
        }
        let (cards, cols, density, single_desktop_cap) = grid_layout.get();
        if cards.is_empty() {
            return None;
        }
        let gap = match density {
            DailyCardDensity::MobileCompact => 7.0,
            DailyCardDensity::DesktopCompact => 10.0,
            DailyCardDensity::DesktopSpacious => 12.0,
        };
        let mut grid = view()
            .grid()
            .grid_template_columns(grid_columns_template(cols))
            .gap(px(gap));
        if single_desktop_cap {
            grid = grid.max_w(px(360.0));
        }
        for svc in cards {
            grid = grid.child(render_daily_card(ui, svc, paused, density, p));
        }
        Some(grid.into_element())
    });

    let mut page_content = view()
        .flex_col()
        .w_full()
        .gap(move || {
            px(if is_win11 {
                16.0
            } else {
                match card_density.get() {
                    DailyCardDensity::DesktopSpacious => 18.0,
                    DailyCardDensity::DesktopCompact => 14.0,
                    DailyCardDensity::MobileCompact => 12.0,
                }
            })
        })
        .px(move || {
            if is_win11 {
                px(if ui.devices_home.width.get() < 780.0 {
                    16.0
                } else {
                    28.0
                })
            } else {
                padding_x()
            }
        })
        .pt(move || {
            px(if is_win11 {
                22.0
            } else {
                match card_density.get() {
                    DailyCardDensity::DesktopSpacious => 16.0,
                    DailyCardDensity::DesktopCompact => 12.0,
                    DailyCardDensity::MobileCompact => 10.0,
                }
            })
        })
        .pb(px(104.0))
        // 1. Conditional Priority Ribbons (Join approvals, Network paused) + Global Diagnostic Slot
        .child(priority_strip(ui, requests, paused, p))
        .child(dynamic(move || {
            let skin = ui.skin();
            if skin == PlatformSkin::AppleDesktop {
                diag_slots::render_global_fault_banner(ui, skin, p)
            } else {
                None
            }
        }))
        // 2. Homogeneous Daily Collaboration Cards (AppleDesktop) or Minimal Local Status Strip (Win11 / Android)
        .child(continuity_bar)
        // 3. Hardware Device Gallery + Headless Bars + Collapsed Offline Bar
        .child(
            view()
                .flex_col()
                .gap(px(14.0))
                .child(when(
                    move || remote_devices.with(Vec::is_empty),
                    move || {
                        let mut card = view()
                            .flex_col()
                            .items_center()
                            .gap(px(10.0))
                            .p(px(24.0))
                            .rounded(px(if is_win11 { 8.0 } else { 22.0 }))
                            .bg(p.bg_card)
                            .border_1()
                            .border_color(p.border);
                        if !is_win11 {
                            card = card.shadow([card_shadow(dark)]);
                        }
                        card.child(empty_state(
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
                            .gap(px(if is_win11 { 12.0 } else { 16.0 }))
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
        );

    if is_win11 {
        page_content = page_content.max_w(px(980.0));
    }

    let scroll_body = if is_win11 {
        view().w_full().items_center().child(page_content)
    } else {
        page_content
    };

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .bg(if is_win11 {
            Color::TRANSPARENT
        } else {
            p.bg_canvas
        })
        .content_offset(ui.devices_home.scroll_offset.get_untracked())
        .on_scroll(move |event: &ScrollEvent| ui.devices_home.scroll_offset.set(event.offset))
        .child(scroll_body)
        .into_element()
}

fn priority_strip(
    ui: Ui,
    requests: Memo<Vec<PendingRequest>>,
    paused: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
    let has_any = computed(move || paused.get() || requests.with(|r| !r.is_empty()));
    dynamic(move || {
        if !has_any.get() {
            return None;
        }
        Some(
            view()
                .flex_col()
                .gap(px(10.0))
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
                            .rounded(px(if is_win11 { 8.0 } else { 14.0 }))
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
                                                                crate::short_id(&r.applicant)
                                                                    .to_owned()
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
                .child(when(paused, move || {
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .rounded(px(if is_win11 { 8.0 } else { 14.0 }))
                        .bg(if is_win11 { p.bg_card } else { p.amber_soft })
                        .border_1()
                        .border_color(if is_win11 {
                            p.border_strong
                        } else {
                            p.amber_border
                        })
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(9.0))
                                .child(icon_view(
                                    UiIcon::Pause,
                                    16.0,
                                    if is_win11 { p.amber } else { p.amber_ink },
                                ))
                                .child(
                                    text("同步已暂停 · 键鼠、剪贴板与通知暂时不会在设备间互通")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if is_win11 { p.text_1 } else { p.amber_ink }),
                                ),
                        )
                        .child(action_button_sm(
                            "恢复同步",
                            ButtonVariant::Primary,
                            p,
                            move || ui.send(Action::ResumeNetwork),
                        ))
                })),
        )
    })
    .into_element()
}

fn local_host_status_strip(
    ui: Ui,
    skin: PlatformSkin,
    paused: Memo<bool>,
    dark: bool,
    p: UiPalette,
) -> AnyElement {
    let summary = computed(move || {
        let services = crate::daily_cards_for_platform();
        let total = services.len();
        let mut enabled_names = Vec::new();
        let mut first_fault: Option<(AclService, CapabilityFault)> = None;
        for &svc in services {
            if ui.daily_service_enabled(svc) {
                enabled_names.push(crate::daily_card_label(svc));
            }
            if first_fault.is_none()
                && let Some(fault) = diag_slots::capability_fault_hint(ui, svc)
            {
                first_fault = Some((svc, fault));
            }
        }
        (enabled_names.len(), total, enabled_names, first_fault)
    });

    let is_win11 = skin == PlatformSkin::FluentWin11;
    let mut strip = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(if is_win11 { 8.0 } else { 14.0 }))
        .bg(move || {
            if !is_win11 && summary.with(|(_, _, _, f)| f.is_some()) {
                p.amber_soft
            } else {
                p.bg_card
            }
        })
        .border_1()
        .border_color(move || {
            if !is_win11 && summary.with(|(_, _, _, f)| f.is_some()) {
                p.amber_border
            } else {
                p.border
            }
        });
    if !is_win11 {
        strip = strip.shadow([card_shadow(dark)]);
    }
    strip
        .child(
            button()
                .accessibility_label(Some(SharedString::from("管理本机协作")))
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .flex_1()
                .min_w(px(0.0))
                .bg(Color::TRANSPARENT)
                .on_press(move || ui.navigate(Route::LocalHost))
                .child(
                    view()
                        .size(px(8.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(move || {
                            let (enabled_cnt, _, _, fault) = summary.get();
                            if fault.is_some() || paused.get() {
                                p.amber
                            } else if enabled_cnt > 0 {
                                p.green
                            } else {
                                p.dot_offline
                            }
                        }),
                )
                .child(
                    text("本机协作")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1)
                        .flex_shrink_0(),
                )
                .child(
                    text(move || {
                        let (enabled_cnt, total, names, fault) = summary.get();
                        if paused.get() {
                            "同步已暂停".to_owned()
                        } else if let Some((_, f)) = fault {
                            f.summary
                        } else if enabled_cnt == 0 {
                            format!("已开启 0/{total} 项能力")
                        } else if skin == PlatformSkin::FluentWin11 {
                            format!("已开启 {enabled_cnt}/{total} 项 · {}", names.join("、"))
                        } else {
                            format!("已开启 {enabled_cnt}/{total} 项能力")
                        }
                    })
                    .text_size(px(12.0))
                    .text_color(move || {
                        if summary.with(|(_, _, _, f)| f.is_some()) {
                            p.amber_ink
                        } else {
                            p.text_2
                        }
                    })
                    .truncate()
                    .flex_1()
                    .min_w(px(0.0)),
                ),
        )
        .child(dynamic(move || {
            if let Some((svc, f)) = summary.with(|(_, _, _, f)| f.clone()) {
                let fix_label = if f.action_label.is_empty() {
                    "去修复 ›"
                } else {
                    f.action_label
                };
                let fault_key = f.fault_key;
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(fix_label)))
                            .flex_shrink_0()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(if is_win11 { 4.0 } else { 8.0 }))
                            .bg(if is_win11 { p.bg_subtle } else { p.bg_card })
                            .border_1()
                            .border_color(if is_win11 { p.border } else { p.amber_border })
                            .hover(|s| s.bg(p.bg_hover))
                            .on_press(move || match svc {
                                AclService::Files => ui.overlay.set(Some(Overlay::FilesOpts)),
                                AclService::Notifications => ui
                                    .overlay
                                    .set(Some(Overlay::NotifOpts(NotifSheetPage::Root))),
                                _ => ui.open_diag(None),
                            })
                            .child(
                                text(fix_label)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.amber_ink),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("不再提示此异常")))
                            .size(px(22.0))
                            .flex_shrink_0()
                            .rounded(px(if is_win11 { 4.0 } else { 6.0 }))
                            .bg(Color::TRANSPARENT)
                            .hover(|s| {
                                s.bg(if is_win11 {
                                    p.bg_hover
                                } else {
                                    p.amber_border
                                })
                            })
                            .items_center()
                            .justify_center()
                            .on_press(move || ui.dismiss_capability_fault(fault_key.clone()))
                            .child(icon_view(
                                UiIcon::Close,
                                11.0,
                                if is_win11 { p.text_2 } else { p.amber_ink },
                            )),
                    )
                    .into_element()
            } else {
                let nav_label = if skin == PlatformSkin::Material3Android {
                    "本机 ›"
                } else {
                    "本机协作 ›"
                };
                button()
                    .accessibility_label(Some(SharedString::from("前往本机协作")))
                    .flex_shrink_0()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(if is_win11 { 4.0 } else { 8.0 }))
                    .bg(if is_win11 {
                        Color::TRANSPARENT
                    } else {
                        p.bg_subtle
                    })
                    .hover(|s| s.bg(if is_win11 { p.bg_hover } else { p.accent_soft }))
                    .on_press(move || ui.navigate(Route::LocalHost))
                    .child(
                        text(nav_label)
                            .text_size(px(12.0))
                            .font_weight(if is_win11 {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::SEMIBOLD
                            })
                            .text_color(if is_win11 { p.text_2 } else { p.accent }),
                    )
                    .into_element()
            }
        }))
        .into_element()
}

fn bento_icon_box(
    icon: UiIcon,
    active: bool,
    density: DailyCardDensity,
    p: UiPalette,
) -> View {
    let (bg, stroke) = if active {
        (p.accent, p.on_accent)
    } else {
        (p.bg_subtle, p.text_2)
    };
    view()
        .size(px(density.icon_box()))
        .rounded(px(8.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .bg(bg)
        .child(icon_view(icon, density.icon_size(), stroke))
}

fn bento_footer_link(label: &'static str, p: UiPalette, on_press: impl Fn() + 'static) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(label)))
        .flex_shrink_0()
        .px(px(5.0))
        .py(px(2.0))
        .rounded(px(6.0))
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.accent_soft))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.accent),
        )
        .into_element()
}

fn daily_tile_shell(
    ui: Ui,
    service: AclService,
    density: DailyCardDensity,
    paused: Memo<bool>,
    p: UiPalette,
) -> View {
    let dark = ui.is_dark();
    let has_fault = computed(move || diag_slots::capability_fault_hint(ui, service).is_some());
    view()
        .flex_col()
        .justify_between()
        .min_w(px(0.0))
        .min_h(px(density.min_h()))
        .gap(px(density.row_gap()))
        .px(px(density.px_pad()))
        .py(px(density.py_pad()))
        .rounded(px(16.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(move || if has_fault.get() { p.amber_border } else { p.border })
        .shadow([card_shadow(dark)])
        .opacity(move || if paused.get() { 0.62_f32 } else { 1.0_f32 })
}

fn daily_tile_footer(
    ui: Ui,
    service: AclService,
    paused: Memo<bool>,
    subtitle: impl Fn() -> String + 'static,
    show_hide_action: impl Fn() -> bool + Copy + 'static,
    link_label: &'static str,
    on_link: impl Fn() + 'static,
    p: UiPalette,
) -> View {
    let label_for_a11y = crate::daily_card_label(service);
    let fault = computed(move || diag_slots::capability_fault_hint(ui, service));
    let on_link = Rc::new(on_link);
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
                .gap(px(4.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    text(move || {
                        if let Some(f) = fault.get() {
                            f.summary
                        } else {
                            subtitle()
                        }
                    })
                    .text_size(px(11.5))
                    .text_color(move || {
                        if fault.with(Option::is_some) {
                            p.amber_ink
                        } else {
                            p.text_3
                        }
                    })
                    .truncate()
                    .min_w(px(0.0))
                    .flex_shrink(1.0),
                )
                .child(when(
                    move || !paused.get() && fault.with(Option::is_none) && show_hide_action(),
                    move || {
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "隐藏{label_for_a11y}卡片"
                            ))))
                            .flex_shrink_0()
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(5.0))
                            .bg(Color::TRANSPARENT)
                            .hover(|s| s.bg(p.bg_hover))
                            .on_press(move || ui.request_hide_daily_card(service))
                            .child(
                                text("· 隐藏")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_3),
                            )
                    },
                )),
        )
        .child(dynamic(move || {
            if let Some(f) = fault.get() {
                let fix_label = if f.action_label.is_empty() {
                    "去修复 ›"
                } else {
                    f.action_label
                };
                let fault_key = f.fault_key;
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(3.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(fix_label)))
                            .flex_shrink_0()
                            .px(px(5.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .bg(p.amber_soft)
                            .hover(|s| s.bg(p.amber_border))
                            .on_press(move || match service {
                                AclService::Files => ui.overlay.set(Some(Overlay::FilesOpts)),
                                AclService::Notifications => ui
                                    .overlay
                                    .set(Some(Overlay::NotifOpts(NotifSheetPage::Root))),
                                _ => ui.open_diag(None),
                            })
                            .child(
                                text(fix_label)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.amber_ink),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("不再提示此异常")))
                            .size(px(20.0))
                            .flex_shrink_0()
                            .rounded(px(6.0))
                            .bg(Color::TRANSPARENT)
                            .hover(|s| s.bg(p.amber_border))
                            .items_center()
                            .justify_center()
                            .on_press(move || ui.dismiss_capability_fault(fault_key.clone()))
                            .child(icon_view(UiIcon::Close, 10.5, p.amber_ink)),
                    )
                    .into_element()
            } else {
                let on_link = on_link.clone();
                bento_footer_link(link_label, p, move || on_link())
            }
        }))
}

fn render_daily_card(
    ui: Ui,
    service: AclService,
    paused: Memo<bool>,
    density: DailyCardDensity,
    p: UiPalette,
) -> AnyElement {
    match service {
        #[cfg(not(target_os = "android"))]
        AclService::DesktopInput => kvm_tile(ui, paused, density, p).into_element(),
        AclService::DesktopStream => remote_desktop_tile(ui, paused, density, p).into_element(),
        AclService::Clipboard => clipboard_tile(ui, paused, density, p).into_element(),
        AclService::Notifications => notifications_tile(ui, paused, density, p).into_element(),
        AclService::Files => files_tile(ui, paused, density, p).into_element(),
        _ => view().into_element(),
    }
}

#[cfg(not(target_os = "android"))]
fn kvm_tile(ui: Ui, paused: Memo<bool>, density: DailyCardDensity, p: UiPalette) -> View {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let kvm = computed(move || {
            ui.state.with(|s| {
                let st = s.desktop_input.status();
                let denied = local_service_denied_count(s, AclService::DesktopInput);
                (
                    st.capable,
                    st.enabled,
                    st.controlling.map(|k| k.to_string()),
                    st.controlled_by.map(|k| k.to_string()),
                    st.arrangement
                        .as_ref()
                        .map(|a| a.placements().len())
                        .unwrap_or(0),
                    denied,
                )
            })
        });
        let active_on = computed(move || !paused.get() && kvm.with(|v| v.1));
        daily_tile_shell(ui, AclService::DesktopInput, density, paused, p)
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
                            .flex_1()
                            .min_w(px(0.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || ui.overlay.set(Some(Overlay::DeskMat)))
                            .child(dynamic(move || {
                                bento_icon_box(UiIcon::CrossScreen, active_on.get(), density, p)
                            }))
                            .child(
                                text("共享键鼠")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1)
                                    .truncate(),
                            ),
                    )
                    .child(dynamic(move || {
                        let (capable, ..) = kvm.get();
                        let disabled = paused.get() || !capable;
                        ios_switch(
                            Some(SharedString::from("开关共享键鼠")),
                            move || active_on.get(),
                            disabled,
                            false,
                            move |next| {
                                ui.set_daily_service_enabled(AclService::DesktopInput, next);
                            },
                            p,
                        )
                    })),
            )
            .child(daily_tile_footer(
                ui,
                AclService::DesktopInput,
                paused,
                move || {
                    if paused.get() {
                        return "已暂停".to_owned();
                    }
                    let (_, enabled, controlling, controlled_by, docked, denied) = kvm.get();
                    if let Some(peer) = controlled_by {
                        let name = ui
                            .state
                            .with_untracked(|s| crate::peer_label(&s.devices, &peer));
                        format!("正被 {name} 控制")
                    } else if let Some(peer) = controlling {
                        let name = ui
                            .state
                            .with_untracked(|s| crate::peer_label(&s.devices, &peer));
                        format!("光标在 {name}")
                    } else if !enabled {
                        "已关闭".to_owned()
                    } else if docked > 0 && denied > 0 {
                        format!("已排齐 {docked} 台 · 排除 {denied} 台")
                    } else if docked > 0 {
                        format!("已排齐 {docked} 台 · 滑边跨屏")
                    } else if denied > 0 {
                        format!("同网互通 · 已排除 {denied} 台")
                    } else {
                        "已开启 · 点击编排屏幕".to_owned()
                    }
                },
                move || !kvm.with(|v| v.1),
                "编排 ›",
                move || ui.overlay.set(Some(Overlay::DeskMat)),
                p,
            ))
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        daily_tile_shell(ui, AclService::DesktopInput, density, paused, p)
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
                            .flex_1()
                            .min_w(px(0.0))
                            .child(bento_icon_box(UiIcon::CrossScreen, false, density, p))
                            .child(
                                text("共享键鼠")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1)
                                    .truncate(),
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
            .child(daily_tile_footer(
                ui,
                AclService::DesktopInput,
                paused,
                || "当前平台暂不支持".to_owned(),
                || true,
                "编排 ›",
                move || ui.overlay.set(Some(Overlay::DeskMat)),
                p,
            ))
    }
}

fn remote_desktop_tile(
    ui: Ui,
    paused: Memo<bool>,
    density: DailyCardDensity,
    p: UiPalette,
) -> View {
    let stream_info = computed(move || {
        ui.state.with(|s| {
            let acl_row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| {
                    acl.services
                        .iter()
                        .find(|r| r.service == AclService::DesktopStream)
                });
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.desktop_stream.host_enabled_state());
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let enabled = acl_row.map(|r| r.enabled).unwrap_or(false);
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let viewer = s
                .desktop_stream
                .host_active_viewer()
                .map(|peer| crate::peer_label(&s.devices, peer));
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let viewer: Option<String> = None;
            let denied = local_service_denied_count(s, AclService::DesktopStream);
            (supported, enabled, viewer, denied)
        })
    });
    let active_on = computed(move || !paused.get() && stream_info.with(|v| v.1));

    daily_tile_shell(ui, AclService::DesktopStream, density, paused, p)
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
                        .flex_1()
                        .min_w(px(0.0))
                        .bg(Color::TRANSPARENT)
                        .on_press(move || {
                            ui.overlay.set(Some(Overlay::RemoteDesktopOpts));
                        })
                        .child(dynamic(move || {
                            bento_icon_box(UiIcon::Monitor, active_on.get(), density, p)
                        }))
                        .child(
                            text("远程桌面")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate(),
                        ),
                )
                .child(dynamic(move || {
                    let (supported, ..) = stream_info.get();
                    let disabled = paused.get() || !supported;
                    ios_switch(
                        Some(SharedString::from("开关远程桌面")),
                        move || active_on.get(),
                        disabled,
                        false,
                        move |next| {
                            ui.set_daily_service_enabled(AclService::DesktopStream, next);
                        },
                        p,
                    )
                })),
        )
        .child(daily_tile_footer(
            ui,
            AclService::DesktopStream,
            paused,
            move || {
                if paused.get() {
                    return "已暂停".to_owned();
                }
                let (supported, enabled, viewer, denied) = stream_info.get();
                if !supported {
                    "当前平台暂不支持".to_owned()
                } else if let Some(who) = viewer {
                    format!("{who} 正在观看")
                } else if !enabled {
                    "已关闭".to_owned()
                } else if denied > 0 {
                    format!("同网可连 · 已排除 {denied} 台")
                } else {
                    "已开启 · 同网成员可连".to_owned()
                }
            },
            move || !stream_info.with(|v| v.1),
            "选项 ›",
            move || ui.overlay.set(Some(Overlay::RemoteDesktopOpts)),
            p,
        ))
}

fn clipboard_tile(ui: Ui, paused: Memo<bool>, density: DailyCardDensity, p: UiPalette) -> View {
    let clip = computed(move || {
        ui.state.with(|s| {
            let denied = local_service_denied_count(s, AclService::Clipboard);
            let default_allow = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| {
                    acl.services
                        .iter()
                        .find(|r| r.service == AclService::Clipboard)
                })
                .is_some_and(|r| r.members_default_allow);
            s.clipboard
                .as_ref()
                .map(|c| (true, c.enabled(), c.allowed_count(), default_allow, denied))
                .unwrap_or((false, false, 0, default_allow, denied))
        })
    });
    let active_on = computed(move || !paused.get() && clip.with(|v| v.1));

    daily_tile_shell(ui, AclService::Clipboard, density, paused, p)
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
                        .flex_1()
                        .min_w(px(0.0))
                        .bg(Color::TRANSPARENT)
                        .on_press(move || ui.overlay.set(Some(Overlay::ClipboardOpts)))
                        .child(dynamic(move || {
                            bento_icon_box(UiIcon::Clipboard, active_on.get(), density, p)
                        }))
                        .child(
                            text("通用剪贴板")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate(),
                        ),
                )
                .child(dynamic(move || {
                    let (present, ..) = clip.get();
                    let disabled = paused.get() || !present;
                    ios_switch(
                        Some(SharedString::from("开关通用剪贴板")),
                        move || active_on.get(),
                        disabled,
                        false,
                        move |next| ui.set_daily_service_enabled(AclService::Clipboard, next),
                        p,
                    )
                })),
        )
        .child(daily_tile_footer(
            ui,
            AclService::Clipboard,
            paused,
            move || {
                if paused.get() {
                    return "已暂停".to_owned();
                }
                let (present, enabled, allowed, default_allow, denied) = clip.get();
                if !present {
                    "暂不可用".to_owned()
                } else if !enabled {
                    "已关闭".to_owned()
                } else if denied > 0 {
                    format!("同网互通 · 已排除 {denied} 台")
                } else if default_allow || allowed > 0 {
                    "文本、图片与文件接力".to_owned()
                } else {
                    "已开启 · 点选项管理设备".to_owned()
                }
            },
            move || !clip.with(|v| v.1),
            "选项 ›",
            move || ui.overlay.set(Some(Overlay::ClipboardOpts)),
            p,
        ))
}

fn notifications_tile(
    ui: Ui,
    paused: Memo<bool>,
    density: DailyCardDensity,
    p: UiPalette,
) -> View {
    let active = computed(move || ui.state.with(crate::notifications_v3::active));
    let notif_configured = computed(move || ui.daily_service_enabled(AclService::Notifications));
    let notif_on = computed(move || !paused.get() && active.get() && notif_configured.get());
    let unread = computed(move || ui.notification_badge_count());
    let denied_cnt = computed(move || {
        ui.state
            .with(|s| local_service_denied_count(s, AclService::Notifications))
    });
    let mute_tick = signal(0u64);
    nsh_core::element::set_interval(std::time::Duration::from_secs(30), move || {
        mute_tick.update(|n| *n = n.wrapping_add(1));
    });

    daily_tile_shell(ui, AclService::Notifications, density, paused, p)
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
                        .flex_1()
                        .min_w(px(0.0))
                        .bg(Color::TRANSPARENT)
                        .on_press(move || {
                            ui.overlay
                                .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
                        })
                        .child(dynamic(move || {
                            bento_icon_box(UiIcon::Bell, notif_on.get(), density, p)
                        }))
                        .child(
                            text("跨设备通知")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate(),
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
                            ui.set_daily_service_enabled(AclService::Notifications, next);
                        },
                        p,
                    )
                })),
        )
        .child(daily_tile_footer(
            ui,
            AclService::Notifications,
            paused,
            move || {
                if paused.get() {
                    return "已暂停".to_owned();
                }
                if !active.get() {
                    return "待联机 · 上线后就绪".to_owned();
                }
                if !notif_configured.get() {
                    return "已关闭".to_owned();
                }
                let _ = mute_tick.get();
                if ui.is_muted_now() {
                    let mins = ui.muted_remaining_minutes();
                    return format!("静音 · 剩 {mins} 分钟");
                }
                let preview = preview_policy_label(ui.notifications.preview.get());
                let count = unread.get();
                let denied = denied_cnt.get();
                if count > 0 {
                    format!("{count} 条待处理 · {preview}")
                } else if denied > 0 {
                    format!("{preview} · 排除 {denied} 台")
                } else {
                    preview.to_owned()
                }
            },
            move || active.get() && !notif_configured.get(),
            "选项 ›",
            move || {
                ui.overlay
                    .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
            },
            p,
        ))
}

fn files_tile(ui: Ui, paused: Memo<bool>, density: DailyCardDensity, p: UiPalette) -> View {
    let files_info = computed(move || {
        ui.state.with(|s| {
            let acl_row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| acl.services.iter().find(|r| r.service == AclService::Files));
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            let enabled = crate::daily_service_enabled_in(s, false, AclService::Files);
            let denied = local_service_denied_count(s, AclService::Files);
            #[cfg(all(
                not(target_os = "android"),
                not(target_arch = "wasm32"),
                any(windows, test, not(feature = "host-runtime"))
            ))]
            let folder_label = match s.files.receive_folder_info() {
                Some((true, path)) => {
                    let display = crate::shell_path(&path);
                    display
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| display.display().to_string())
                }
                _ => "下载".to_owned(),
            };
            #[cfg(not(all(
                not(target_os = "android"),
                not(target_arch = "wasm32"),
                any(windows, test, not(feature = "host-runtime"))
            )))]
            let folder_label = "系统下载".to_owned();
            (supported, enabled, denied, folder_label)
        })
    });
    let active_on = computed(move || !paused.get() && files_info.with(|v| v.1));

    daily_tile_shell(ui, AclService::Files, density, paused, p)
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
                        .flex_1()
                        .min_w(px(0.0))
                        .bg(Color::TRANSPARENT)
                        .on_press(move || ui.overlay.set(Some(Overlay::FilesOpts)))
                        .child(dynamic(move || {
                            bento_icon_box(UiIcon::File, active_on.get(), density, p)
                        }))
                        .child(
                            text("接收文件")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate(),
                        ),
                )
                .child(dynamic(move || {
                    let (supported, ..) = files_info.get();
                    let disabled = paused.get() || !supported;
                    ios_switch(
                        Some(SharedString::from("开关接收文件")),
                        move || active_on.get(),
                        disabled,
                        false,
                        move |next| ui.set_daily_service_enabled(AclService::Files, next),
                        p,
                    )
                })),
        )
        .child(daily_tile_footer(
            ui,
            AclService::Files,
            paused,
            move || {
                if paused.get() {
                    return "已暂停".to_owned();
                }
                let (supported, enabled, denied, folder) = files_info.get();
                if !supported {
                    "当前平台暂不支持".to_owned()
                } else if !enabled {
                    "已关闭".to_owned()
                } else if denied > 0 {
                    format!("存至 {folder} · 排除 {denied} 台")
                } else {
                    format!("存至 {folder}")
                }
            },
            move || !files_info.with(|v| v.1),
            "选项 ›",
            move || ui.overlay.set(Some(Overlay::FilesOpts)),
            p,
        ))
}

fn format_win11_relay_label(raw: &str) -> (String, bool) {
    if let Some(rest) = raw.strip_prefix("中转偏慢 · ") {
        (format!("中继 · {rest}"), true)
    } else if let Some(rest) = raw.strip_prefix("中转 ") {
        (format!("中继 · {rest}"), true)
    } else if raw == "中转连接" {
        ("中继".to_owned(), true)
    } else if raw.contains("中继") || raw.contains("中转") {
        (raw.to_owned(), true)
    } else {
        (raw.to_owned(), false)
    }
}

fn peer_health_pill(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    let id_badge = peer_id.clone();
    let badge_state = computed(move || diag_slots::peer_health_badge(ui, &id_badge));
    dynamic(move || {
        let b = badge_state.get();
        if ui.skin() == PlatformSkin::FluentWin11 {
            let (calm_label, is_relay) = format_win11_relay_label(&b.label);
            let needs_reprobe = is_relay
                || matches!(
                    b.tone,
                    PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
                );
            if needs_reprobe {
                let pid_nav = peer_id.clone();
                let pid_reprobe = peer_id.clone();
                let ink = p.amber_ink;
                let link_label = format!("{calm_label} ›");
                return view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "查看中继与连接设置：{calm_label}"
                            ))))
                            .flex_row()
                            .items_center()
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(Color::TRANSPARENT)
                            .hover(move |s| s.bg(p.bg_hover))
                            .on_press(move || {
                                if is_relay {
                                    ui.navigate(Route::SettingsPage(SettingsSheetPage::Relay));
                                } else {
                                    ui.open_diag(Some(pid_nav.clone()));
                                }
                            })
                            .child(
                                text(link_label)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ink),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("重新探测直连")))
                            .h(px(20.0))
                            .px(px(6.0))
                            .rounded(px(4.0))
                            .bg(Color::TRANSPARENT)
                            .border_1()
                            .border_color(p.border)
                            .hover(move |s| s.bg(p.bg_hover))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                ui.send(Action::ReprobeMemberDirect {
                                    peer_id: pid_reprobe.clone(),
                                });
                                ui.show_toast("正在重新探测直连路径…".into());
                            })
                            .child(
                                text("重新探测直连")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(p.text_2),
                            ),
                    )
                    .into_element();
            }
            let ink = match b.tone {
                PeerHealthTone::Offline => p.text_3,
                _ => p.text_2,
            };
            return text(calm_label)
                .text_size(px(12.0))
                .text_color(ink)
                .into_element();
        }
        let (bg, border, ink) = match b.tone {
            PeerHealthTone::Normal => (Color::TRANSPARENT, Color::TRANSPARENT, p.text_2),
            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect => {
                (p.amber_soft, p.amber_border, p.amber_ink)
            }
            PeerHealthTone::Offline => (p.bg_subtle, p.border, p.text_2),
        };
        if b.clickable_diag {
            let pid = peer_id.clone();
            let a11y = format!("查看连接诊断：{}", b.label);
            if b.dismissible_slow {
                let pid_dismiss = peer_id.clone();
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .rounded_full()
                    .bg(p.amber_soft)
                    .border_1()
                    .border_color(p.amber_border)
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(a11y)))
                            .flex_row()
                            .items_center()
                            .gap(px(3.0))
                            .pl(px(7.0))
                            .pr(px(4.0))
                            .py(px(1.5))
                            .rounded_full()
                            .bg(Color::TRANSPARENT)
                            .hover(|s| s.bg(p.amber_border))
                            .on_press(move || ui.open_diag(Some(pid.clone())))
                            .child(
                                text(b.label)
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ink),
                            )
                            .child(
                                text("›")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(ink),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("不再提醒此设备慢连接")))
                            .size(px(18.0))
                            .mr(px(2.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(Color::TRANSPARENT)
                            .hover(|s| s.bg(p.amber_border))
                            .items_center()
                            .justify_center()
                            .on_press(move || ui.dismiss_slow_peer(pid_dismiss.clone()))
                            .child(icon_view(UiIcon::Close, 9.5, ink)),
                    )
                    .into_element()
            } else {
                let mut btn = button()
                    .accessibility_label(Some(SharedString::from(a11y)))
                    .flex_row()
                    .items_center()
                    .gap(px(3.0))
                    .px(px(7.0))
                    .py(px(1.5))
                    .rounded_full()
                    .bg(if bg.is_transparent() { p.bg_subtle } else { bg })
                    .border_1()
                    .border_color(if border.is_transparent() {
                        p.border
                    } else {
                        border
                    })
                    .hover(|s| s.bg(p.bg_hover))
                    .on_press(move || ui.open_diag(Some(pid.clone())))
                    .child(
                        text(b.label)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ink),
                    );
                if matches!(
                    b.tone,
                    PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
                ) {
                    btn = btn.child(
                        text("›")
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ink),
                    );
                }
                btn.into_element()
            }
        } else {
            text(b.label)
                .text_size(px(12.0))
                .text_color(ink)
                .into_element()
        }
    })
    .into_element()
}

fn screen_thumb_view(
    w: f32,
    h: f32,
    label: String,
    palette: (Color, Color, Color),
    hovered: bool,
    can_stream: bool,
    skin: PlatformSkin,
    dark: bool,
    p: UiPalette,
) -> View {
    let (c1, c2, c3) = palette;
    let is_android_touch = skin == PlatformSkin::Material3Android;
    let is_win11 = skin == PlatformSkin::FluentWin11;
    let show_hover = hovered && !is_android_touch;
    let mut thumb = view()
        .relative()
        .w(px(w))
        .h(px(h))
        .p(px(6.0))
        .rounded(px(if is_win11 { 4.0 } else { 9.0 }))
        .border(px(if is_win11 { 1.5 } else { 2.5 }))
        .border_color(if show_hover {
            p.accent
        } else if dark {
            p.border_strong
        } else {
            p.terminal_border
        })
        .bg_linear_to_br()
        .gradient_from(c1)
        .gradient_via(c2)
        .gradient_to(c3);
    if !is_win11 {
        thumb = thumb.shadow([BoxShadow {
            offset_y: px(6.0),
            blur: px(16.0),
            color: if show_hover {
                if dark {
                    Color::rgba(96, 165, 250, 72)
                } else {
                    Color::rgba(0, 122, 255, 62)
                }
            } else if dark {
                Color::rgba(0, 0, 0, 96)
            } else {
                Color::rgba(15, 23, 42, 38)
            },
            ..BoxShadow::default()
        }]);
    }
    thumb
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
        // Screen label pill + Android touch affordance corner badge
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(4.0))
                .w_full()
                .child(
                    view()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .bg(Color::rgba(15, 23, 42, 180))
                        .child(
                            text(label)
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.stream_text),
                        ),
                )
                .child((is_android_touch && can_stream).then(|| {
                    view()
                        .px(px(5.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .bg(p.accent)
                        .child(
                            text(if w < 100.0 { "▶" } else { "▶ 观看" })
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.on_accent),
                        )
                })),
        )
        // Desktop hover blue wash + centered pill
        .child(when(
            move || show_hover,
            move || {
                view()
                    .absolute()
                    .inset_0()
                    .bg(if dark {
                        Color::rgba(96, 165, 250, 52)
                    } else {
                        Color::rgba(0, 122, 255, 48)
                    })
                    .items_center()
                    .justify_center()
                    .child(
                        view()
                            .px(px(9.0))
                            .py(px(4.0))
                            .rounded_full()
                            .bg(p.bg_card)
                            .border_1()
                            .border_color(p.accent_border)
                            .shadow([BoxShadow {
                                offset_y: px(4.0),
                                blur: px(12.0),
                                color: Color::rgba(0, 0, 0, 56),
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
    let dark = ui.is_dark();
    let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
    let drag_over = signal(false);
    let stage_hovered = signal(false);
    let hovered_display = signal(None::<usize>);

    let id_stage = id.clone();
    let id_stream = id.clone();
    let id_health = id.clone();
    let id_files = id.clone();
    let id_more = id.clone();
    let id_drop = id.clone();
    let id_sel = id.clone();
    let id_hz = id.clone();

    let is_inspected = computed(move || {
        is_win11 && ui.selected_inspector_peer.with(|sel| sel.as_deref() == Some(id_sel.as_str()))
    });

    let peer_hz_tag = computed(move || {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            let live_hz = ui.state.with(|s| {
                if s.desktop_stream.viewing_peer() == Some(id_hz.as_str()) {
                    let displays = &s.desktop_stream.playback().displays.displays;
                    displays
                        .iter()
                        .find(|d| d.primary && d.refresh_hz > 0)
                        .or_else(|| displays.iter().find(|d| d.refresh_hz > 0))
                        .map(|d| d.refresh_hz as u16)
                } else {
                    #[cfg(any(windows, test, not(feature = "host-runtime")))]
                    {
                        id_hz
                            .parse()
                            .ok()
                            .and_then(|vk| s.desktop_input.status().display_refresh_hz.get(&vk))
                            .and_then(|hzs| hzs.iter().flatten().copied().find(|&hz| hz > 0))
                    }
                    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                    {
                        None
                    }
                }
            });
            live_hz.or_else(|| ui.peer_stream_caps(&id_hz).custom_max_fps)
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            let _ = &id_hz;
            None::<u16>
        }
    });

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
                let live_displays = if s.desktop_stream.viewing_peer() == Some(peer_str.as_str()) {
                    Some(&s.desktop_stream.playback().displays.displays)
                } else {
                    None
                };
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
                        let hz = live_displays
                            .and_then(|ds| ds.get(idx))
                            .map(|d| d.refresh_hz)
                            .filter(|&hz| hz > 0);
                        let label = if raw.len() == 1 {
                            match hz {
                                Some(hz) => {
                                    format!("{}×{} · {hz} Hz", r.right - r.left, r.bottom - r.top)
                                }
                                None => format!("{}×{}", r.right - r.left, r.bottom - r.top),
                            }
                        } else {
                            let base = if idx == 0 {
                                "主屏".to_owned()
                            } else {
                                format!("屏 {}", idx + 1)
                            };
                            match hz {
                                Some(hz) => format!("{base} · {hz} Hz"),
                                None => base,
                            }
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

    // Hardware Stage (1-click direct desktop stream via screen thumbnail; never a separate button)
    let stage = view()
        .w_full()
        .h(px(if is_win11 { 140.0 } else { 156.0 }))
        .rounded(px(if is_win11 { 4.0 } else { 14.0 }))
        .bg(p.bg_subtle)
        .border_1()
        .border_color(p.border)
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
                        let can_stream = can_stream_sig.get();
                        let hovered = stage_hovered.get() && can_stream;
                        screen_thumb_view(
                            w,
                            h,
                            label.clone(),
                            palette,
                            hovered,
                            can_stream,
                            ui.skin(),
                            dark,
                            p,
                        )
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
                                let can_stream = can_stream_sig.get();
                                let hovered =
                                    hovered_display.get() == Some(idx) && can_stream;
                                screen_thumb_view(
                                    w,
                                    h,
                                    thumb_label.clone(),
                                    palette,
                                    hovered,
                                    can_stream,
                                    ui.skin(),
                                    dark,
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
                .bg(p.bg_card)
                .border_1()
                .border_color(p.accent_border)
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
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(5.0))
                        .child(dynamic(move || {
                            if !is_win11 {
                                return None;
                            }
                            peer_hz_tag.get().map(|hz| {
                                view()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(p.bg_subtle)
                                    .child(
                                        text(format!("{hz} Hz"))
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_2),
                                    )
                            })
                        }))
                        .child(mesh_ip_pill(ui, row, p)),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .min_h(px(18.0))
                .child(peer_health_pill(ui, id_health, p))
                .child(when(
                    move || row.with(|r| r.kvm_denied),
                    move || exception_chip("键鼠已禁止", p),
                ))
                .child(when(
                    move || row.with(|r| r.stream_denied),
                    move || exception_chip("远程桌面已禁止", p),
                ))
                .child(when(
                    move || row.with(|r| r.clip_denied),
                    move || exception_chip("剪贴板已禁止", p),
                ))
                .child(when(
                    move || row.with(|r| r.files_denied),
                    move || exception_chip("收文件已禁止", p),
                ))
                .child(when(
                    move || row.with(|r| r.notif_denied),
                    move || exception_chip("通知已禁止", p),
                ))
                .child(when(
                    move || row.with(|r| !r.can_stream),
                    move || exception_chip("桌面未开放", p),
                )),
        );

    // Bottom Actions Row: strictly `[↑ 发文件]` + optional Dev `[终端]` + `[•••]`/`[⋮]`
    let btn_h = if is_win11 { 32.0 } else { 36.0 };
    let btn_r = if is_win11 { 4.0 } else { 11.0 };
    let mut send_btn = button()
        .accessibility_label(Some(SharedString::from("发文件")))
        .flex_1()
        .h(px(btn_h))
        .px(px(12.0))
        .rounded(px(btn_r))
        .bg(if is_win11 { p.bg_card } else { p.bg_subtle })
        .items_center()
        .justify_center()
        .hover(move |s| {
            if is_win11 {
                s.bg(p.bg_hover)
            } else {
                s.bg(p.accent_soft).text_color(p.accent)
            }
        })
        .on_press(move || {
            ui.overlay.set(Some(Overlay::SendFile {
                peer: Some(id_files.clone()),
            }));
        })
        .child(
            text("↑ 发文件")
                .text_size(px(if is_win11 { 12.5 } else { 13.0 }))
                .font_weight(if is_win11 {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::SEMIBOLD
                })
                .text_color(p.text_1),
        );
    if is_win11 {
        send_btn = send_btn.border_1().border_color(p.border_strong);
    }

    let mut more_btn = button()
        .accessibility_label(Some(SharedString::from("单机选项")))
        .size(px(btn_h))
        .flex_shrink_0()
        .rounded(px(btn_r))
        .bg(if is_win11 { p.bg_card } else { p.bg_subtle })
        .items_center()
        .justify_center()
        .hover(|s| s.bg(p.bg_hover))
        .on_press(move || {
            ui.open_device_options(id_more.clone(), false);
        })
        .child(
            text(move || {
                if ui.skin() == PlatformSkin::Material3Android {
                    "⋮"
                } else {
                    "•••"
                }
            })
            .text_size(px(13.0))
            .font_weight(FontWeight::BOLD)
            .text_color(p.text_2),
        );
    if is_win11 {
        more_btn = more_btn.border_1().border_color(p.border_strong);
    }

    let actions = view()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .child(send_btn)
        .child(dev_terminal_shortcut(ui, row, btn_h, p))
        .child(more_btn);

    let mut card_view = view()
        .relative()
        .flex_col()
        .gap(px(if is_win11 { 10.0 } else { 13.0 }))
        .p(px(if is_win11 { 12.0 } else { 14.0 }))
        .rounded(px(if is_win11 { 8.0 } else { 22.0 }))
        .bg(move || if drag_over.get() { p.green_soft } else { p.bg_card })
        .border_1()
        .border_color(move || {
            if drag_over.get() {
                p.green
            } else if is_inspected.get() {
                p.accent
            } else {
                p.border
            }
        });
    if !is_win11 {
        card_view = card_view.shadow([card_shadow(dark)]);
    }
    let card_view = card_view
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
                .rounded(px(if is_win11 { 6.0 } else { 17.0 }))
                .border_2()
                .border_dashed()
                .border_color(p.green)
                .bg(p.green_soft)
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
    let dark = ui.is_dark();
    let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
    let id_health = id.clone();
    let id_files = id.clone();
    let id_more = id.clone();
    let id_drop = id.clone();
    let drag_over = signal(false);

    let mut bar = view()
        .relative()
        .min_h(px(60.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(if is_win11 { 8.0 } else { 18.0 }))
        .bg(move || if drag_over.get() { p.green_soft } else { p.bg_card })
        .border_1()
        .border_color(move || if drag_over.get() { p.green } else { p.border });
    if !is_win11 {
        bar = bar.shadow([card_shadow(dark)]);
    }
    let bar = bar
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
                                                format!("无头服务器 · {} 个活跃会话 ·", r.ws_count)
                                            } else {
                                                "无头服务器 ·".to_owned()
                                            }
                                        })
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                )
                                .child(peer_health_pill(ui, id_health, p))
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
                                            .bg(p.accent_soft)
                                            .border_1()
                                            .border_color(p.accent_border)
                                            .hover(|s| s.bg(p.bg_hover))
                                            .on_press(move || ui.navigate(Route::Mesh))
                                            .child(
                                                text(label)
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.accent_ink),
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
                            ui.open_device_options(id_more.clone(), false);
                        })
                        .child(
                            text(move || {
                                if ui.skin() == PlatformSkin::Material3Android {
                                    "⋮"
                                } else {
                                    "•••"
                                }
                            })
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
                .bg(p.green_soft)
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
    let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
    view()
        .flex_col()
        .gap(px(8.0))
        .child(
            button()
                .w_full()
                .px(px(15.0))
                .py(px(11.0))
                .rounded(px(if is_win11 { 8.0 } else { 14.0 }))
                .bg(p.bg_card)
                .border_1()
                .border_color(p.border)
                .hover(|s| s.bg(p.bg_hover))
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
    let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
    let id_health = id.clone();
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(15.0))
        .py(px(11.0))
        .rounded(px(if is_win11 { 8.0 } else { 14.0 }))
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
                        .gap(px(2.0))
                        .min_w(px(0.0))
                        .child(
                            text(move || row.with(|r| device_label(&r.device)))
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_2)
                                .truncate(),
                        )
                        .child(view().flex_row().items_center().child(peer_health_pill(
                            ui, id_health, p,
                        ))),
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
                    ui.open_device_options(id.clone(), false);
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
            let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
            return Some(
                button()
                    .accessibility_label(Some(SharedString::from("虚拟 IP 冲突，点击前往私网修复")))
                    .h(px(20.0))
                    .px(px(7.0))
                    .rounded(px(if is_win11 { 4.0 } else { 10.0 }))
                    .bg(if is_win11 { p.bg_subtle } else { p.amber_soft })
                    .border_1()
                    .border_color(if is_win11 { p.border } else { p.amber_border })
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
                .border_color(p.border)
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

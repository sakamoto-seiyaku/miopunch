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
    element::{AnyElement, dynamic, each, set_clipboard_text, when},
    prelude::*,
};

use crate::{
    AddDeviceSheetPage, InspectorSubpage, NotifSheetPage, Overlay, Route, Ui,
    diag_slots::{self, CapabilityFault, DiagStepTone, PeerHealthTone, evaluate_topbar_health},
    node::{Action, Device, PendingRequest, Snapshot},
    shell_win11_v4::fluent_toggle_switch,
    terminal_launch::{self, LaunchOutcome},
    theme_v4::{
        PlatformSkin, fluent_card_inset_shadow, fluent_stage_border, screen_thumb_gradient,
        tabular_text,
    },
    ui_icons::{FLUENT_ICON_STROKE, UiIcon, icon_view, icon_with_stroke},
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
        color: crate::theme_v4::card_shadow_color(dark),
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
    if cfg!(target_os = "android") && service == AclService::DesktopInput {
        return false;
    }
    let Ok(node_id) = device.id.parse::<NodeId>() else {
        return false;
    };
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == service))
        .is_some_and(|row| {
            !crate::settings_sheet_v4::acl_peer_allowed(
                row.members_default_allow,
                &row.peer_rules,
                &node_id,
            )
        })
}

fn local_service_denied_count(snapshot: &Snapshot, service: AclService) -> usize {
    if cfg!(target_os = "android") && service == AclService::DesktopInput {
        return 0;
    }
    let Some(row) = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == service))
    else {
        return 0;
    };
    snapshot
        .devices
        .iter()
        .filter(|d| !d.own)
        .filter_map(|d| d.id.parse::<NodeId>().ok())
        .filter(|nid| {
            !crate::settings_sheet_v4::acl_peer_allowed(
                row.members_default_allow,
                &row.peer_rules,
                nid,
            )
        })
        .count()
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

fn screen_thumb_index(seed: &str) -> usize {
    seed.bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize))
}

fn peer_is_relay_or_degraded(badge: &diag_slots::PeerHealthBadge) -> bool {
    matches!(
        badge.tone,
        PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
    ) || badge.label.contains("中继")
        || badge.label.contains("中转")
}

fn trigger_add_device(ui: Ui) {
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

    let is_win11 = ui.skin() == PlatformSkin::FluentWin11;
    let is_android = ui.skin() == PlatformSkin::Material3Android;
    let insp_open = computed(move || {
        is_win11 && ui.selected_inspector_peer.with(Option::is_some)
    });

    let device_cols = computed(move || {
        let raw_w = ui.devices_home.width.get();
        let avail_w = if is_win11 {
            (raw_w - 48.0 - if insp_open.get() { 344.0 } else { 0.0 }).max(320.0)
        } else {
            raw_w
        };
        let base_cols = if avail_w >= 1040.0 {
            3u16
        } else if avail_w >= 620.0 {
            2u16
        } else {
            1u16
        };
        if insp_open.get() {
            base_cols.min(2)
        } else {
            base_cols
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
    let continuity_bar = dynamic(move || {
        let skin = ui.skin();
        match skin {
            PlatformSkin::FluentWin11 => {
                Some(win11_mini_tiles_strip(ui, visible_daily_cards, paused, insp_open, p))
            }
            PlatformSkin::Material3Android => {
                Some(android_local_pills_strip(ui, visible_daily_cards, paused, p))
            }
            PlatformSkin::AppleDesktop => {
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
            }
        }
    });

    let win11_head = dynamic(move || {
        if ui.skin() != PlatformSkin::FluentWin11 {
            return None;
        }
        Some(render_win11_daily_header(ui, remote_devices, p))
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
        // 0. Win11 Fluent 2 Page Header (.w-head)
        .child(win11_head)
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
        // 2. Local Host Quick Controls (Win11 5 mini-tiles / Android M3 pill chips / Apple 5 cards)
        .child(continuity_bar)
        // 3. Hardware Device Gallery + Headless Bars + Collapsed Offline Bar
        .child(
            view()
                .flex_col()
                .gap(px(14.0))
                .child(when(
                    move || remote_devices.with(Vec::is_empty),
                    move || {
                        let empty_radius = if is_win11 {
                            8.0
                        } else if is_android {
                            24.0
                        } else {
                            22.0
                        };
                        let mut card = view()
                            .flex_col()
                            .items_center()
                            .gap(px(10.0))
                            .p(px(24.0))
                            .rounded(px(empty_radius))
                            .bg(p.bg_card)
                            .border_1()
                            .border_color(p.border);
                        if !is_win11 {
                            card = card.shadow([card_shadow(dark)]);
                        }
                        card.child(empty_state(
                            "还没有其他设备",
                            "点击「+ 添加设备」，把你的电脑或手机接入同一私有网络。",
                            p,
                        ))
                        .child(action_button_sm(
                            "添加第一台设备",
                            ButtonVariant::Primary,
                            p,
                            move || trigger_add_device(ui),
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
                                    .flex_shrink_0()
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
                    let ribbon_radius = if is_win11 {
                        8.0
                    } else if ui.skin() == PlatformSkin::Material3Android {
                        24.0
                    } else {
                        14.0
                    };
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .rounded(px(ribbon_radius))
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
                                    text("同步已暂停 · 键鼠、桌面、剪贴板、通知与文件互通暂时停用")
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
                })),
        )
    })
    .into_element()
}

fn render_win11_daily_header(
    ui: Ui,
    remote_devices: Memo<Vec<RemoteDeviceCard>>,
    p: UiPalette,
) -> AnyElement {
    let requests = computed(move || ui.state.with(|s| s.requests.len()));
    let topbar = computed(move || evaluate_topbar_health(ui));

    let relay_alert = computed(move || {
        let mut relay_peers = Vec::new();
        remote_devices.with(|rows| {
            for r in rows {
                if !r.connected {
                    continue;
                }
                let b = diag_slots::peer_health_badge(ui, &r.device.id);
                if peer_is_relay_or_degraded(&b) {
                    relay_peers.push((r.device.id.clone(), device_label(&r.device)));
                }
            }
        });
        relay_peers
    });

    let status_drop = dynamic(move || {
        let h = topbar.get();
        let dot = match h.tone {
            DiagStepTone::Green => p.green,
            DiagStepTone::BlueInfo => p.accent,
            DiagStepTone::Amber => p.amber,
            DiagStepTone::Red => p.red,
            DiagStepTone::Muted => p.dot_offline,
        };
        let is_fault = h.has_blocking_fault;
        button()
            .accessibility_label(Some(SharedString::from("网络状态与快捷控制")))
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(4.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .hover(move |s| s.bg(p.bg_hover))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
            .on_press(move || {
                if is_fault {
                    ui.open_diag(None);
                } else if ui.overlay.get_untracked() == Some(Overlay::StatusPopover) {
                    ui.overlay.set(None);
                } else {
                    ui.overlay.set(Some(Overlay::StatusPopover));
                }
            })
            .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(dot))
            .child(
                tabular_text(h.pill_label)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(p.text_1),
            )
            .child(icon_with_stroke(
                UiIcon::ChevronDown,
                12.0,
                p.text_3,
                FLUENT_ICON_STROKE,
            ))
    });

    let relay_badge = dynamic(move || {
        let peers = relay_alert.get();
        let (first_id, first_name) = peers.first()?.clone();
        let count = peers.len();
        let label = if count == 1 {
            format!("{first_name} 经中继 · 体检")
        } else {
            format!("{count} 台经中继 · 体检")
        };
        Some(
            button()
                .accessibility_label(Some(SharedString::from(format!("查看中继诊断：{label}"))))
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .h(px(28.0))
                .px(px(9.0))
                .rounded(px(4.0))
                .bg(Color::TRANSPARENT)
                .border_1()
                .border_color(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || {
                    if count == 1 {
                        ui.open_diag(Some(first_id.clone()));
                    } else {
                        ui.open_diag(None);
                    }
                })
                .child(view().size(px(7.0)).flex_shrink_0().rounded_full().bg(p.amber))
                .child(
                    tabular_text(label)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(p.text_2),
                ),
        )
    });

    let add_btn = button()
        .accessibility_label(Some(SharedString::from("添加设备")))
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(32.0))
        .px(px(12.0))
        .rounded(px(4.0))
        .bg(p.accent)
        .hover(move |s| s.bg(p.accent_hover))
        .active(|s| s.opacity(0.85))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || trigger_add_device(ui))
        .child(icon_with_stroke(
            UiIcon::Plus,
            13.5,
            p.on_accent,
            FLUENT_ICON_STROKE,
        ))
        .child(
            tabular_text(move || {
                let n = requests.get();
                if n > 0 {
                    format!("添加设备 ({n})")
                } else {
                    "添加设备".to_owned()
                }
            })
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.on_accent),
        );

    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(10.0))
                .child(
                    text("我的设备")
                        .text_size(px(28.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(status_drop)
                .child(relay_badge),
        )
        .child(add_btn)
        .into_element()
}

fn daily_service_icon(service: AclService) -> UiIcon {
    match service {
        AclService::DesktopInput => UiIcon::CrossScreen,
        AclService::DesktopStream => UiIcon::Monitor,
        AclService::Clipboard => UiIcon::Clipboard,
        AclService::Notifications => UiIcon::Bell,
        AclService::Files => UiIcon::File,
        _ => UiIcon::HostSliders,
    }
}

fn daily_service_short_status(ui: Ui, service: AclService, paused: bool) -> String {
    if paused {
        return "已暂停".to_owned();
    }
    if let Some(fault) = diag_slots::capability_fault_hint(ui, service) {
        return fault.summary;
    }
    let enabled = ui.daily_service_enabled(service);
    if !enabled {
        return "已关闭".to_owned();
    }
    match service {
        AclService::DesktopStream => {
            if let Some(viewer_id) = ui.snapshot_desktop_stream_active_viewer() {
                let name = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &viewer_id));
                format!("{name} 观看中")
            } else {
                "已开启".to_owned()
            }
        }
        AclService::Files => {
            let active = ui.snapshot_files_active_count();
            if active > 0 {
                format!("{active} 个传输中")
            } else if let Some(folder) = ui.snapshot_files_receive_folder() {
                format!("存至 {folder}")
            } else {
                "存至 下载".to_owned()
            }
        }
        AclService::Notifications => {
            let unread = ui.notification_badge_count();
            if ui.is_muted_now() {
                format!("静音 {}m", ui.muted_remaining_minutes())
            } else if unread > 0 {
                format!("{unread} 条待处理")
            } else {
                "已开启".to_owned()
            }
        }
        _ => "已开启".to_owned(),
    }
}

fn win11_mini_tiles_strip(
    ui: Ui,
    visible_daily_cards: Memo<Vec<AclService>>,
    paused: Memo<bool>,
    insp_open: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    let cols = computed(move || {
        let count = visible_daily_cards.with(Vec::len).max(1);
        let raw_w = ui.devices_home.width.get();
        let avail = (raw_w - 48.0 - if insp_open.get() { 344.0 } else { 0.0 }).max(320.0);
        if avail >= 760.0 {
            count.min(5) as u16
        } else if avail >= 520.0 {
            count.min(3) as u16
        } else {
            count.min(2) as u16
        }
    });

    dynamic(move || {
        let services = visible_daily_cards.get();
        let hidden_count = ui.hidden_daily_cards_count();
        if services.is_empty() && hidden_count == 0 {
            return view().into_element();
        }
        let compact = insp_open.get();
        let mut container = view().flex_col().gap(px(6.0));
        if !services.is_empty() {
            let mut grid = view()
                .grid()
                .grid_template_columns(grid_columns_template(cols.get()))
                .gap(px(if compact { 6.0 } else { 8.0 }));

            for svc in services {
                let title = crate::daily_card_label(svc);
                let icon = daily_service_icon(svc);
                let svc_on = computed(move || !paused.get() && ui.daily_service_enabled(svc));
                let svc_fault = computed(move || diag_slots::capability_fault_hint(ui, svc));
                let svc_supported = computed(move || {
                    ui.state.with(|s| {
                        s.host_features
                            .as_ref()
                            .and_then(|f| f.local_acl.as_ref())
                            .and_then(|acl| acl.services.iter().find(|r| r.service == svc))
                            .map(|r| r.supported)
                            .unwrap_or(true)
                    })
                });

                let mut tile = view()
                    .flex_col()
                    .min_w(px(0.0))
                    .justify_between()
                    .gap(px(if compact { 4.0 } else { 5.0 }))
                    .px(px(if compact { 9.0 } else { 12.0 }))
                    .py(px(if compact { 8.0 } else { 10.0 }))
                    .rounded(px(6.0))
                    .bg(p.bg_card)
                    .border_1()
                    .border_color(move || {
                        if svc_fault.with(Option::is_some) {
                            p.amber_border
                        } else {
                            p.border
                        }
                    });
                if let Some(sheen) = fluent_card_inset_shadow(p) {
                    tile = tile.shadow([sheen]);
                }
                grid = grid.child(
                    tile
                        .child(
                            view()
                                .flex_row()
                                .min_w(px(0.0))
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(
                                    button()
                                        .accessibility_label(Some(SharedString::from(format!(
                                            "打开本机协作：{title}"
                                        ))))
                                        .flex_row()
                                        .items_center()
                                        .gap(px(7.0))
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .bg(Color::TRANSPARENT)
                                        .on_press(move || {
                                            ui.local_host_expanded.set(Some(svc));
                                            ui.navigate(Route::LocalHost);
                                        })
                                        .child(dynamic(move || {
                                            icon_with_stroke(
                                                icon,
                                                15.0,
                                                if svc_on.get() { p.text_2 } else { p.text_3 },
                                                FLUENT_ICON_STROKE,
                                            )
                                        }))
                                        .child(
                                            text(title)
                                                .text_size(px(if compact { 12.0 } else { 13.0 }))
                                                .font_weight(FontWeight::NORMAL)
                                                .text_color(move || {
                                                    if svc_on.get() { p.text_1 } else { p.text_3 }
                                                })
                                                .truncate(),
                                        ),
                                )
                                .child(dynamic(move || {
                                    let disabled = paused.get() || !svc_supported.get();
                                    fluent_toggle_switch(
                                        Some(SharedString::from(format!("开关{title}"))),
                                        move || svc_on.get(),
                                        disabled,
                                        false,
                                        move |next| ui.set_daily_service_enabled(svc, next),
                                        p,
                                    )
                                })),
                        )
                        .child(
                            button()
                                .accessibility_label(Some(SharedString::from(format!(
                                    "管理{title}详细选项"
                                ))))
                                .w_full()
                                .min_w(px(0.0))
                                .flex_row()
                                .items_center()
                                .bg(Color::TRANSPARENT)
                                .on_press(move || {
                                    ui.local_host_expanded.set(Some(svc));
                                    ui.navigate(Route::LocalHost);
                                })
                                .child(
                                    tabular_text(move || {
                                        daily_service_short_status(ui, svc, paused.get())
                                    })
                                    .text_size(px(11.5))
                                    .text_color(move || {
                                        if svc_fault.with(Option::is_some) {
                                            p.amber_ink
                                        } else {
                                            p.text_2
                                        }
                                    })
                                    .truncate(),
                                ),
                        ),
                );
            }
            container = container.child(grid);
        }

        if hidden_count > 0 {
            container = container.child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        tabular_text(format!("已隐藏 {hidden_count} 项协作卡片"))
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("恢复已隐藏的协作卡片")))
                            .flex_shrink_0()
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(4.0))
                            .bg(p.bg_card)
                            .border_1()
                            .border_color(p.border)
                            .hover(move |s| s.bg(p.bg_hover))
                            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                for &svc in crate::daily_cards_for_platform() {
                                    if ui.is_daily_card_hidden(svc) {
                                        ui.restore_daily_card_fail_closed(svc);
                                    }
                                }
                            })
                            .child(
                                text("恢复显示")
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_2),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("管理首页协作卡片")))
                            .flex_shrink_0()
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(4.0))
                            .bg(Color::TRANSPARENT)
                            .hover(move |s| s.bg(p.bg_hover))
                            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                ui.overlay.set(Some(Overlay::DailyCardsCustomize));
                            })
                            .child(
                                text("管理卡片")
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.accent_ink),
                            ),
                    ),
            );
        }

        container.into_element()
    })
    .into_element()
}

fn android_local_pills_strip(
    ui: Ui,
    visible_daily_cards: Memo<Vec<AclService>>,
    paused: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    dynamic(move || {
        let services = visible_daily_cards.get();
        let hidden_count = ui.hidden_daily_cards_count();
        if services.is_empty() && hidden_count == 0 {
            return view().into_element();
        }
        let mut row = view().flex_row().flex_wrap().items_center().gap(px(8.0));

        for svc in services {
            let title = crate::daily_card_label(svc);
            let icon = daily_service_icon(svc);
            let svc_on = computed(move || !paused.get() && ui.daily_service_enabled(svc));
            let svc_fault = computed(move || diag_slots::capability_fault_hint(ui, svc));

            row = row.child(dynamic(move || {
                let on = svc_on.get();
                let fault: Option<CapabilityFault> = svc_fault.get();
                let (bg, border, ink) = if fault.is_some() {
                    (p.amber_soft, p.amber_border, p.amber_ink)
                } else if on {
                    (p.primary_container, p.accent_border, p.on_primary_container)
                } else {
                    (p.bg_card, p.border, p.text_2)
                };
                let status_hint = if fault.is_some() {
                    "异常".to_owned()
                } else if paused.get() {
                    "暂停".to_owned()
                } else if on {
                    "开".to_owned()
                } else {
                    "关".to_owned()
                };
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "{title} · {status_hint}"
                    ))))
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .min_h(px(48.0))
                    .px(px(14.0))
                    .rounded_full()
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .hover(move |s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.84))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .on_press(move || {
                        ui.local_host_expanded.set(Some(svc));
                        ui.navigate(Route::LocalHost);
                    })
                    .child(icon_view(icon, 16.0, ink))
                    .child(
                        text(title)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink),
                    )
                    .child(
                        tabular_text(status_hint)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ink),
                    )
            }));
        }

        if hidden_count > 0 {
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "恢复已隐藏的 {hidden_count} 项协作卡片"
                    ))))
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .min_h(px(48.0))
                    .px(px(14.0))
                    .rounded_full()
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border)
                    .hover(move |s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.84))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .on_press(move || {
                        for &svc in crate::daily_cards_for_platform() {
                            if ui.is_daily_card_hidden(svc) {
                                ui.restore_daily_card_fail_closed(svc);
                            }
                        }
                    })
                    .child(
                        tabular_text(format!("已隐藏 {hidden_count} 项 · 恢复"))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    ),
            );
        }

        row.into_element()
    })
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
        let skin = ui.skin();
        if skin == PlatformSkin::FluentWin11 {
            let (calm_label, is_relay) = format_win11_relay_label(&b.label);
            let is_warn = is_relay
                || matches!(
                    b.tone,
                    PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
                );
            if is_warn {
                let pid_nav = peer_id.clone();
                return button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "查看连接诊断：{calm_label}"
                    ))))
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(3.0))
                    .h(px(20.0))
                    .px(px(5.0))
                    .ml(px(-5.0))
                    .rounded(px(4.0))
                    .bg(Color::TRANSPARENT)
                    .hover(move |s| s.bg(p.bg_hover))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .on_press(move || {
                        ui.open_diag(Some(pid_nav.clone()));
                    })
                    .child(
                        tabular_text(calm_label)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(p.amber_ink),
                    )
                    .child(icon_with_stroke(
                        UiIcon::ChevronRight,
                        11.0,
                        p.amber_ink,
                        FLUENT_ICON_STROKE,
                    ))
                    .into_element();
            }
            let ink = match b.tone {
                PeerHealthTone::Offline => p.text_3,
                _ => p.text_2,
            };
            return tabular_text(calm_label)
                .text_size(px(12.0))
                .text_color(ink)
                .into_element();
        }

        let is_android = skin == PlatformSkin::Material3Android;
        let is_warn = peer_is_relay_or_degraded(&b);
        let (bg, border, ink) = if is_warn {
            (p.amber_soft, p.amber_border, p.amber_ink)
        } else {
            match b.tone {
                PeerHealthTone::Normal => (Color::TRANSPARENT, Color::TRANSPARENT, p.text_2),
                PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect => {
                    (p.amber_soft, p.amber_border, p.amber_ink)
                }
                PeerHealthTone::Offline => (p.bg_subtle, p.border, p.text_2),
            }
        };

        if b.clickable_diag || is_warn {
            let pid = peer_id.clone();
            let a11y = format!("查看连接诊断：{}", b.label);
            if b.dismissible_slow && !is_android {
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
                            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                            .on_press(move || ui.open_diag(Some(pid.clone())))
                            .child(
                                tabular_text(b.label)
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ink),
                            )
                            .child(icon_view(UiIcon::ChevronRight, 10.5, ink)),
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
                    .justify_center()
                    .gap(px(4.0))
                    .px(px(if is_android { 12.0 } else { 7.0 }))
                    .py(px(if is_android { 0.0 } else { 1.5 }))
                    .rounded_full()
                    .bg(if bg.is_transparent() { p.bg_subtle } else { bg })
                    .border_1()
                    .border_color(if border.is_transparent() {
                        p.border
                    } else {
                        border
                    })
                    .hover(|s| s.bg(p.bg_hover))
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .on_press(move || ui.open_diag(Some(pid.clone())))
                    .child(
                        tabular_text(b.label)
                            .text_size(px(if is_android { 12.0 } else { 11.0 }))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ink),
                    );
                if is_android {
                    btn = btn.min_h(px(48.0));
                } else if is_warn {
                    btn = btn.child(icon_view(UiIcon::ChevronRight, 10.5, ink));
                }
                btn.into_element()
            }
        } else {
            tabular_text(b.label)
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
    let thumb = view()
        .relative()
        .w(px(w))
        .h(px(h))
        .p(px(6.0))
        .rounded(px(if is_win11 { 6.0 } else { 9.0 }))
        .border(px(if is_win11 { 1.0 } else { 2.5 }))
        .border_color(if show_hover {
            p.accent
        } else if is_win11 {
            if dark {
                Color::rgba(255, 255, 255, 28)
            } else {
                Color::rgba(255, 255, 255, 115)
            }
        } else if dark {
            p.border_strong
        } else {
            p.terminal_border
        })
        .bg_linear_to_br()
        .gradient_from(c1)
        .gradient_via(c2)
        .gradient_to(c3)
        .shadow([BoxShadow {
            offset_y: px(if is_win11 { 6.0 } else { 6.0 }),
            blur: px(if is_win11 { 16.0 } else { 16.0 }),
            color: if show_hover {
                p.accent_border
            } else {
                crate::theme_v4::thumb_shadow_color(dark)
            },
            ..BoxShadow::default()
        }]);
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
                .bg(crate::theme_v4::thumb_chrome_bg())
                .border_1()
                .border_color(crate::theme_v4::thumb_chrome_border())
                .child(
                    view()
                        .w(relative(0.45))
                        .h(px(3.0))
                        .rounded(px(2.0))
                        .bg(crate::theme_v4::thumb_chrome_bar_strong()),
                )
                .child(
                    view()
                        .w(relative(0.82))
                        .h(px(2.5))
                        .rounded(px(2.0))
                        .bg(crate::theme_v4::thumb_chrome_bar_soft()),
                )
                .child(
                    view()
                        .w(relative(0.58))
                        .h(px(2.5))
                        .rounded(px(2.0))
                        .bg(crate::theme_v4::thumb_chrome_bar_soft()),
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
                        .bg(crate::theme_v4::thumb_label_scrim())
                        .child(
                            tabular_text(label)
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
                    .bg(p.accent_soft)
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
                                color: crate::theme_v4::elevated_pill_shadow_color(),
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
    let skin = ui.skin();
    let is_win11 = skin == PlatformSkin::FluentWin11;
    let is_android = skin == PlatformSkin::Material3Android;
    let drag_over = signal(false);
    let stage_hovered = signal(false);
    let hovered_display = signal(None::<usize>);

    let id_stage = id.clone();
    let id_stream = id.clone();
    let id_health = id.clone();
    let id_dot = id.clone();
    let id_files = id.clone();
    let id_more = id.clone();
    let id_inbound = id.clone();
    let id_drop = id.clone();
    let id_sel = id.clone();
    let id_hz = id.clone();

    let is_inspected = computed(move || {
        is_win11 && ui.selected_inspector_peer.with(|sel| sel.as_deref() == Some(id_sel.as_str()))
    });
    let any_inspected = computed(move || {
        is_win11 && ui.selected_inspector_peer.with(Option::is_some)
    });
    let dot_is_relay = computed(move || {
        let badge = diag_slots::peer_health_badge(ui, &id_dot);
        peer_is_relay_or_degraded(&badge)
    });

    let peer_hz_tag = computed(move || {
        if row.with(|r| r.is_headless) {
            return None::<u16>;
        }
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

    let thumb_base_idx = screen_thumb_index(&id);
    let palette = screen_thumb_gradient(&p, thumb_base_idx);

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

    let can_stream_sig = computed(move || row.with(|r| !r.is_headless && r.can_stream));

    // Hardware Stage (1-click direct desktop stream via screen thumbnail; never a separate button)
    let stage = view()
        .w_full()
        .h(move || {
            let base = if is_win11 { 134.0 } else { 156.0 };
            px(if any_inspected.get() { base * 0.88 } else { base })
        })
        .rounded(px(if is_win11 { 4.0 } else { 14.0 }))
        .bg(p.bg_subtle)
        .border_1()
        .border_color(if is_win11 {
            fluent_stage_border(p)
        } else {
            p.border
        })
        .relative()
        .overflow_hidden()
        .child(dynamic(move || {
            if row.with(|r| r.is_headless) {
                return view().into_element();
            }
            let scale = if any_inspected.get() { 0.88_f32 } else { 1.0_f32 };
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
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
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
                            w * scale,
                            h * scale,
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
                    let disp_palette = screen_thumb_gradient(&p, thumb_base_idx + idx);
                    thumbs = thumbs.child(
                        button()
                            .accessibility_label(move || {
                                let n = row.with(|r| device_label(&r.device));
                                Some(SharedString::from(format!(
                                    "进入 {n} {a11y_label} 桌面画面"
                                )))
                            })
                            .w(px(w * scale))
                            .h(px(h * scale))
                            .p(px(0.0))
                            .rounded(px(9.0))
                            .bg(Color::TRANSPARENT)
                            .disabled(move || !can_stream_sig.get())
                            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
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
                                    w * scale,
                                    h * scale,
                                    thumb_label.clone(),
                                    disp_palette,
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
    let denied_count = computed(move || {
        row.with(|r| {
            usize::from(!is_android && r.kvm_denied)
                + usize::from(r.stream_denied)
                + usize::from(r.clip_denied)
                + usize::from(r.files_denied)
                + usize::from(r.notif_denied)
        })
    });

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
                        .child(
                            view()
                                .size(px(7.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(move || {
                                    if dot_is_relay.get() {
                                        p.amber
                                    } else {
                                        p.green
                                    }
                                }),
                        )
                        .child(
                            text(move || row.with(|r| device_label(&r.device)))
                                .text_size(px(if is_win11 { 14.0 } else { 15.5 }))
                                .font_weight(if is_win11 {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::BOLD
                                })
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
                            if !is_win11 || row.with(|r| r.is_headless) {
                                return None;
                            }
                            peer_hz_tag.get().map(|hz| {
                                view()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(p.bg_subtle)
                                    .child(
                                        tabular_text(format!("{hz} Hz"))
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
                .child(dynamic(move || {
                    let n = denied_count.get();
                    if n == 0 {
                        return None;
                    }
                    let pid_in = id_inbound.clone();
                    let mut btn = button()
                        .accessibility_label(Some(SharedString::from(format!(
                            "已限制 {n} 项本机权限，点击管理"
                        ))))
                        .flex_shrink_0()
                        .px(px(if is_android { 8.0 } else { 4.0 }))
                        .py(px(1.0))
                        .rounded(px(if is_win11 { 4.0 } else { 6.0 }))
                        .bg(Color::TRANSPARENT)
                        .hover(move |s| s.bg(p.bg_hover))
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                        .on_press(move || {
                            if ui.skin() == PlatformSkin::FluentWin11 {
                                ui.selected_inspector_peer.set(Some(pid_in.clone()));
                                ui.inspector_subpage.set(InspectorSubpage::Inbound);
                            } else {
                                ui.open_device_options(pid_in.clone(), false);
                            }
                        })
                        .child(
                            tabular_text(format!("· 限制 {n} 项"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_3),
                        );
                    if is_android {
                        btn = btn.min_h(px(48.0));
                    }
                    Some(btn)
                }))
                .child(when(
                    move || row.with(|r| !r.is_headless && !r.can_stream),
                    move || {
                        text("· 桌面未开放")
                            .text_size(px(11.5))
                            .text_color(p.text_3)
                    },
                )),
        );

    // Bottom Actions Row: strictly `[发文件]` + optional Dev `[终端]` + `[•••]`/`[⋮]`
    let btn_h = if is_android {
        48.0
    } else if is_win11 {
        32.0
    } else {
        36.0
    };
    let btn_r = if is_android {
        24.0
    } else if is_win11 {
        4.0
    } else {
        11.0
    };
    let mut send_btn = button()
        .accessibility_label(Some(SharedString::from("发文件")))
        .flex_row()
        .flex_1()
        .h(px(btn_h))
        .px(px(12.0))
        .gap(px(6.0))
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
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            ui.overlay.set(Some(Overlay::SendFile {
                peer: Some(id_files.clone()),
            }));
        })
        .child(if is_win11 {
            icon_with_stroke(UiIcon::Upload, 13.5, p.text_2, FLUENT_ICON_STROKE)
        } else {
            icon_view(UiIcon::Upload, 14.5, p.text_2).into_element()
        })
        .child(
            text("发文件")
                .text_size(px(if is_win11 { 12.5 } else { 13.0 }))
                .font_weight(if is_win11 {
                    FontWeight::NORMAL
                } else {
                    FontWeight::SEMIBOLD
                })
                .text_color(p.text_1),
        );
    if is_win11 {
        send_btn = send_btn
            .border_1()
            .border_color(p.border_strong)
            .border_b_color(p.ctrl_border_bottom);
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
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            ui.open_device_options(id_more.clone(), false);
        })
        .child(dynamic(move || match ui.skin() {
            PlatformSkin::Material3Android => {
                icon_view(UiIcon::MoreV, 18.0, p.text_2).into_element()
            }
            PlatformSkin::FluentWin11 => {
                icon_with_stroke(UiIcon::MoreH, 15.0, p.text_2, FLUENT_ICON_STROKE)
            }
            PlatformSkin::AppleDesktop => icon_view(UiIcon::MoreH, 15.0, p.text_2).into_element(),
        }));
    if is_win11 {
        more_btn = more_btn
            .border_1()
            .border_color(p.border_strong)
            .border_b_color(p.ctrl_border_bottom);
    }

    let actions = view()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .child(send_btn)
        .child(dev_terminal_shortcut(ui, row, btn_h, p))
        .child(more_btn);

    let card_radius = if is_win11 {
        8.0
    } else if is_android {
        24.0
    } else {
        22.0
    };
    let mut card_view = view()
        .relative()
        .flex_col()
        .gap(px(if is_win11 { 10.0 } else { 13.0 }))
        .p(px(if is_win11 { 12.0 } else { 14.0 }))
        .rounded(px(card_radius))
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
    if is_win11 {
        if let Some(sheen) = fluent_card_inset_shadow(p) {
            card_view = card_view.shadow([sheen]);
        }
    } else {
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
    let skin = ui.skin();
    let is_win11 = skin == PlatformSkin::FluentWin11;
    let is_android = skin == PlatformSkin::Material3Android;
    let id_health = id.clone();
    let id_dot = id.clone();
    let id_files = id.clone();
    let id_more = id.clone();
    let id_drop = id.clone();
    let drag_over = signal(false);

    let dot_is_relay = computed(move || {
        let badge = diag_slots::peer_health_badge(ui, &id_dot);
        peer_is_relay_or_degraded(&badge)
    });

    let btn_h = if is_android {
        48.0
    } else if is_win11 {
        32.0
    } else {
        34.0
    };
    let btn_r = if is_android {
        24.0
    } else if is_win11 {
        4.0
    } else {
        11.0
    };
    let bar_radius = if is_win11 {
        8.0
    } else if is_android {
        24.0
    } else {
        18.0
    };

    let mut bar = view()
        .relative()
        .min_h(px(60.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(bar_radius))
        .bg(move || if drag_over.get() { p.green_soft } else { p.bg_card })
        .border_1()
        .border_color(move || if drag_over.get() { p.green } else { p.border });
    if !is_win11 {
        bar = bar.shadow([card_shadow(dark)]);
    }

    let mut send_btn = button()
        .accessibility_label(Some(SharedString::from("发文件")))
        .flex_row()
        .flex_shrink_0()
        .h(px(btn_h))
        .px(px(12.0))
        .gap(px(5.0))
        .rounded(px(btn_r))
        .bg(if is_win11 { p.bg_card } else { p.bg_subtle })
        .items_center()
        .justify_center()
        .hover(move |s| {
            if is_win11 {
                s.bg(p.bg_hover)
            } else {
                s.bg(p.accent_soft)
            }
        })
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            ui.overlay.set(Some(Overlay::SendFile {
                peer: Some(id_files.clone()),
            }));
        })
        .child(if is_win11 {
            icon_with_stroke(UiIcon::Upload, 13.5, p.text_2, FLUENT_ICON_STROKE)
        } else {
            icon_view(UiIcon::Upload, 14.0, p.text_2).into_element()
        })
        .child(
            text("发文件")
                .text_size(px(12.5))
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
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            ui.open_device_options(id_more.clone(), false);
        })
        .child(dynamic(move || match ui.skin() {
            PlatformSkin::Material3Android => {
                icon_view(UiIcon::MoreV, 18.0, p.text_2).into_element()
            }
            PlatformSkin::FluentWin11 => {
                icon_with_stroke(UiIcon::MoreH, 15.0, p.text_2, FLUENT_ICON_STROKE)
            }
            PlatformSkin::AppleDesktop => icon_view(UiIcon::MoreH, 15.0, p.text_2).into_element(),
        }));
    if is_win11 {
        more_btn = more_btn
            .border_1()
            .border_color(p.border_strong)
            .border_b_color(p.ctrl_border_bottom);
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
                        .rounded(px(if is_win11 { 6.0 } else { 10.0 }))
                        .bg(p.bg_subtle)
                        .items_center()
                        .justify_center()
                        .child(if is_win11 {
                            icon_with_stroke(UiIcon::Server, 18.0, p.text_2, FLUENT_ICON_STROKE)
                        } else {
                            icon_view(UiIcon::Server, 18.0, p.text_2).into_element()
                        }),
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
                                        .bg(move || {
                                            if dot_is_relay.get() {
                                                p.amber
                                            } else {
                                                p.green
                                            }
                                        }),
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
                                    tabular_text(move || {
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
                .flex_shrink_0()
                .items_center()
                .gap(px(7.0))
                .child(send_btn)
                .child(dev_terminal_shortcut(ui, row, btn_h, p))
                .child(more_btn),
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
    let skin = ui.skin();
    let is_win11 = skin == PlatformSkin::FluentWin11;
    let is_android = skin == PlatformSkin::Material3Android;
    let radius = if is_win11 {
        8.0
    } else if is_android {
        24.0
    } else {
        14.0
    };

    let mut header_btn = button()
        .w_full()
        .px(px(15.0))
        .py(px(11.0))
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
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
                    tabular_text(move || {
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
        .child(dynamic(move || {
            let icon = if expanded.get() {
                UiIcon::ChevronDown
            } else {
                UiIcon::ChevronRight
            };
            if is_win11 {
                icon_with_stroke(icon, 13.0, p.text_3, FLUENT_ICON_STROKE)
            } else {
                icon_view(icon, 13.0, p.text_3).into_element()
            }
        }));
    if is_android {
        header_btn = header_btn.min_h(px(48.0));
    }

    view()
        .flex_col()
        .rounded(px(radius))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(header_btn)
        .child(when(expanded, move || {
            view().flex_col().child(each(
                offline,
                |row| row.device.id.clone(),
                move |row, _| offline_device_row(ui, row, p),
            ))
        }))
}

fn offline_device_row(ui: Ui, row: ReadSignal<RemoteDeviceCard>, p: UiPalette) -> AnyElement {
    let id = row.with_untracked(|r| r.device.id.clone());
    let skin = ui.skin();
    let is_win11 = skin == PlatformSkin::FluentWin11;
    let is_android = skin == PlatformSkin::Material3Android;
    let id_health = id.clone();

    let mut opt_btn = button()
        .accessibility_label(Some(SharedString::from("单机选项")))
        .flex_shrink_0()
        .h(px(if is_android { 48.0 } else { 30.0 }))
        .min_w(px(if is_android { 48.0 } else { 30.0 }))
        .px(px(if is_android { 14.0 } else { 10.0 }))
        .rounded(px(if is_android {
            24.0
        } else if is_win11 {
            4.0
        } else {
            9.0
        }))
        .bg(if is_win11 { p.bg_card } else { p.bg_subtle })
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .hover(|s| s.bg(p.bg_hover))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            ui.open_device_options(id.clone(), false);
        })
        .child(
            text("选项")
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_2),
        );
    if is_win11 {
        opt_btn = opt_btn
            .border_1()
            .border_color(p.border_strong)
            .child(icon_with_stroke(
                UiIcon::ChevronRight,
                11.0,
                p.text_3,
                FLUENT_ICON_STROKE,
            ));
    }

    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(15.0))
        .py(px(10.0))
        .border_t_1()
        .border_t_color(p.border)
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
        .child(opt_btn)
        .into_element()
}

fn mesh_ip_pill(ui: Ui, row: ReadSignal<RemoteDeviceCard>, p: UiPalette) -> AnyElement {
    dynamic(move || {
        if !ui.mesh_lens_enabled.get() {
            return None;
        }
        let (conflict, ip) = row.with(|r| (r.mesh_conflict, r.mesh_ip.clone()));
        let skin = ui.skin();
        let is_win11 = skin == PlatformSkin::FluentWin11;
        let is_android = skin == PlatformSkin::Material3Android;
        if conflict {
            if is_android {
                return Some(
                    button()
                        .accessibility_label(Some(SharedString::from(
                            "虚拟 IP 冲突，点击前往私网修复",
                        )))
                        .min_h(px(48.0))
                        .bg(Color::TRANSPARENT)
                        .items_center()
                        .justify_center()
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                        .on_press(move || ui.navigate(Route::Mesh))
                        .child(
                            view()
                                .h(px(24.0))
                                .px(px(10.0))
                                .rounded_full()
                                .bg(p.amber_soft)
                                .border_1()
                                .border_color(p.amber_border)
                                .items_center()
                                .justify_center()
                                .child(
                                    text("IP 冲突")
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.amber_ink),
                                ),
                        )
                        .into_element(),
                );
            }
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
            if is_android {
                return button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "复制私网地址 {ip_val}"
                    ))))
                    .min_h(px(48.0))
                    .bg(Color::TRANSPARENT)
                    .items_center()
                    .justify_center()
                    .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                    .on_press(move || {
                        let _ = set_clipboard_text(ip_copy.clone());
                        ui.show_toast(format!("已复制私网地址 {}", ip_copy));
                    })
                    .child(
                        view()
                            .h(px(24.0))
                            .px(px(10.0))
                            .rounded_full()
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border)
                            .items_center()
                            .justify_center()
                            .child(
                                text(ip_val)
                                    .font_family("Consolas, monospace")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_2),
                            ),
                    )
                    .into_element();
            }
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
                    let _ = set_clipboard_text(ip_copy.clone());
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
            let skin = ui.skin();
            let is_win11 = skin == PlatformSkin::FluentWin11;
            let is_android = skin == PlatformSkin::Material3Android;
            let (target, ws_count, top_ws) =
                row.with(|r| (device_label(&r.device), r.ws_count, r.top_ws.clone()));
            let label = if ws_count > 0 {
                format!("终端 ·{ws_count}")
            } else {
                "终端".to_owned()
            };
            let btn_r = if is_android {
                24.0
            } else if is_win11 {
                4.0
            } else {
                11.0
            };
            let mut btn = button()
                .accessibility_label(Some(SharedString::from(format!("打开 {target} 终端"))))
                .h(px(height))
                .px(px(11.0))
                .flex_shrink_0()
                .rounded(px(btn_r))
                .bg(if is_win11 { p.bg_card } else { p.bg_subtle })
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .hover(move |s| {
                    if is_win11 {
                        s.bg(p.bg_hover)
                    } else {
                        s.bg(p.accent_soft)
                    }
                })
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || {
                    let pref = ui.preferred_terminal.get_untracked();
                    match terminal_launch::launch_or_copy(&target, top_ws.as_deref(), &pref) {
                        LaunchOutcome::Launched(c) => ui.show_toast(format!("已打开终端：{c}")),
                        LaunchOutcome::Copied(c) => ui.show_toast(format!("已复制命令：{c}")),
                        LaunchOutcome::Failed(m) => ui.show_toast(m),
                    }
                })
                .child(if is_win11 {
                    icon_with_stroke(UiIcon::Terminal, 13.0, p.text_2, FLUENT_ICON_STROKE)
                } else {
                    icon_view(UiIcon::Terminal, 13.0, p.text_2).into_element()
                })
                .child(
                    tabular_text(label)
                        .text_size(px(12.5))
                        .font_weight(if is_win11 {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::SEMIBOLD
                        })
                        .text_color(p.text_1),
                );
            if is_win11 {
                btn = btn.border_1().border_color(p.border_strong);
            }
            btn
        })
    })
    .into_element()
}

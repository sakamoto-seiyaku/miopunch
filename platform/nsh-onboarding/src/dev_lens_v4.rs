//! Scheme E2 Dev Lens (Variant A*): Apple porcelain workstation cards with
//! 114px anodized obsidian terminal stages, live `tmux` workspace sessions,
//! native terminal launcher, outbound port forwarding (1.25fr), local Serve
//! whitelist with master switch (1fr), and Apple Sheet modals.

use std::collections::BTreeSet;
use std::rc::Rc;

use miocube_types::{
    NodeId,
    host_ipc::{AclService, ForwardProtocol, ForwardRuleSummary, ServeRuleProtocol, ServeRuleSummary},
};
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, each, set_clipboard, when},
    prelude::*,
};

use crate::{
    Overlay, SettingsSheetPage, Ui,
    node::{Action, Device, Snapshot, TerminalPeerWorkspaces},
    terminal_launch::{self, LaunchOutcome},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, RADIUS_SM, Tone, UiPalette, action_button, action_button_sm,
        action_button_xs, apple_group_card, apple_list_row, apple_seg_bar, apple_seg_item,
        apple_sheet, badge, control_height, empty_state, inline_note, ios_switch, obsidian_stage,
        raised_pill,
    },
};

const TERM_PREFS: [(&str, &str, &str); 5] = [
    ("system", "系统默认终端", "系统默认"),
    ("ghostty", "Ghostty", "Ghostty"),
    ("wezterm", "WezTerm", "WezTerm"),
    ("wt", "Windows Terminal", "Win Terminal"),
    ("copy_only", "仅复制命令", "仅复制"),
];

fn terminal_short_label(app: &str) -> &'static str {
    TERM_PREFS
        .iter()
        .find(|(key, _, _)| *key == app)
        .map(|(_, _, short)| *short)
        .unwrap_or("系统默认")
}

#[derive(Clone, PartialEq)]
struct DevHostItem {
    device: Device,
    route_label: String,
    is_relay: bool,
    workspaces: TerminalPeerWorkspaces,
}

#[derive(Clone, PartialEq)]
struct RestrictedHostItem {
    device: Device,
    connected: bool,
    reason: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ServeMasterState {
    tcp_enabled: bool,
    udp_enabled: bool,
    has_udp_rules: bool,
}

impl ServeMasterState {
    fn effective_enabled(self) -> bool {
        self.tcp_enabled || (self.has_udp_rules && self.udp_enabled)
    }

    fn protocol_enabled(self, protocol: ForwardProtocol) -> bool {
        match protocol {
            ForwardProtocol::Tcp => self.tcp_enabled,
            ForwardProtocol::Udp => self.udp_enabled,
        }
    }
}

fn peer_display_name(device: &Device) -> String {
    device
        .display_name
        .clone()
        .unwrap_or_else(|| crate::short_id(&device.id).to_owned())
}

fn ssh_target_for_peer(snapshot: &Snapshot, peer_id: &str) -> String {
    snapshot
        .devices
        .iter()
        .find(|d| d.id == peer_id)
        .map(peer_display_name)
        .unwrap_or_else(|| peer_id.to_owned())
}

fn peer_mesh_ipv4(snapshot: &Snapshot, peer_id: &str) -> Option<String> {
    let vn = snapshot.virtual_network.as_ref()?;
    if !vn.enabled {
        return None;
    }
    vn.peers
        .iter()
        .find(|peer| peer.peer.to_string() == peer_id)
        .and_then(|peer| peer.ipv4.clone())
}

fn terminal_acl_state(snapshot: &Snapshot, device: &Device) -> (bool, bool, bool) {
    let Ok(node_id) = device.id.parse::<NodeId>() else {
        return (true, true, true);
    };
    let Some(remote) = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.remote_acl.as_ref())
    else {
        return (true, true, true);
    };
    let Some(svc) = remote
        .services
        .iter()
        .find(|s| s.provider == node_id && s.service == AclService::Terminal)
    else {
        return (true, true, true);
    };
    (
        svc.supported.unwrap_or(true),
        svc.enabled.unwrap_or(true),
        svc.allowed,
    )
}

fn serve_master_state(snapshot: &Snapshot) -> ServeMasterState {
    let local_services = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .map(|acl| acl.services.as_slice())
        .unwrap_or(&[]);
    let serve_rules = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.serve_rules.as_deref())
        .unwrap_or(&[]);
    let tcp_enabled = local_services
        .iter()
        .find(|s| s.service == AclService::TcpForward)
        .map(|s| s.enabled)
        .unwrap_or_else(|| {
            serve_rules
                .iter()
                .any(|r| r.protocol != ServeRuleProtocol::Udp && r.master_enabled)
        });
    let udp_enabled = local_services
        .iter()
        .find(|s| s.service == AclService::UdpForward)
        .map(|s| s.enabled)
        .unwrap_or_else(|| {
            serve_rules
                .iter()
                .any(|r| r.protocol == ServeRuleProtocol::Udp && r.master_enabled)
        });
    let has_udp_rules = serve_rules
        .iter()
        .any(|r| r.protocol == ServeRuleProtocol::Udp);
    ServeMasterState {
        tcp_enabled,
        udp_enabled,
        has_udp_rules,
    }
}

fn local_service_acl_gaps(
    snapshot: &Snapshot,
    service: AclService,
    peers: &[NodeId],
) -> (bool, bool, Vec<NodeId>) {
    let local_acl = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref());
    let has_local_acl = local_acl.is_some();
    let row = local_acl.and_then(|acl| acl.services.iter().find(|s| s.service == service));
    let master_enabled = row.map(|r| r.enabled).unwrap_or_else(|| {
        let master = serve_master_state(snapshot);
        match service {
            AclService::UdpForward => master.protocol_enabled(ForwardProtocol::Udp),
            _ => master.protocol_enabled(ForwardProtocol::Tcp),
        }
    });
    let missing_peers = peers
        .iter()
        .copied()
        .filter(|peer| row.is_none_or(|r| r.peer_rules.get(peer) != Some(&true)))
        .collect();
    (has_local_acl, master_enabled, missing_peers)
}

fn compact_stage_route_label(route_label: &str) -> String {
    let trimmed = route_label.trim();
    if trimmed.is_empty() || trimmed == "链路状态未报告" || trimmed == "未选中路径" {
        "已就绪".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn format_bind_endpoint(bind_addr: &str) -> String {
    if let Some(port) = bind_addr.strip_prefix("127.0.0.1:") {
        format!("localhost:{port}")
    } else if let Some(port) = bind_addr.strip_prefix("[::1]:") {
        format!("localhost:{port}")
    } else {
        bind_addr.to_owned()
    }
}

fn format_remote_endpoint(peer_label: &str, target: &str) -> String {
    if let Some(port) = target
        .strip_prefix("127.0.0.1:")
        .or_else(|| target.strip_prefix("[::1]:"))
    {
        format!("{peer_label}:{port}")
    } else {
        format!("{peer_label} ({target})")
    }
}

fn launch_terminal_action(ui: Ui, peer: &str, workspace: Option<&str>) {
    let preferred = ui.preferred_terminal.get_untracked();
    match terminal_launch::launch_or_copy(peer, workspace, &preferred) {
        LaunchOutcome::Launched(cmd) => ui.show_toast(format!("已打开终端：{cmd}")),
        LaunchOutcome::Copied(cmd) => ui.show_toast(format!("已复制终端命令：{cmd}")),
        LaunchOutcome::Failed(msg) => ui.show_toast(msg),
    }
}

fn suggest_local_port(forwards: &[ForwardRuleSummary], preferred: u16) -> u16 {
    let used: BTreeSet<u16> = forwards
        .iter()
        .filter_map(|r| r.bind_addr.parse::<std::net::SocketAddr>().ok())
        .map(|addr| addr.port())
        .collect();
    let mut candidate = preferred;
    while used.contains(&candidate) && candidate < u16::MAX {
        candidate += 1;
    }
    candidate
}

fn sheet_input(
    label: &'static str,
    placeholder: &'static str,
    value: Signal<String>,
    auto_focus: bool,
    on_submit: Option<Rc<dyn Fn()>>,
    p: UiPalette,
) -> nsh_base::Input {
    let mut field = input()
        .label(label)
        .placeholder(placeholder)
        .value(move || value.get())
        .on_change(move |v: &str| value.set(v.to_owned()))
        .h(px(control_height(32.0)))
        .px(px(10.0))
        .border_1()
        .border_color(p.border_strong)
        .rounded(px(RADIUS_SM))
        .bg(p.bg_card)
        .text_color(p.text_1)
        .focus(|style| style.border_color(p.accent));
    if auto_focus {
        field = field.auto_focus(true);
    }
    if let Some(submit) = on_submit {
        field = field.on_submit(move |_: &str| submit());
    }
    field
}

pub(crate) fn render(ui: Ui, p: UiPalette) -> AnyElement {
    let partitioned = computed(move || {
        ui.state.with(|snapshot| {
            let mut workstations = Vec::new();
            let mut restricted = Vec::new();
            for device in snapshot.devices.iter().filter(|d| !d.own) {
                let (supported, enabled, allowed) = terminal_acl_state(snapshot, device);
                let (route_label, connected, _) =
                    crate::devices_v3::device_connection(snapshot, device);
                let link_ready = connected || route_label == "链路状态未报告";
                if link_ready && supported && enabled && allowed {
                    let workspaces = snapshot
                        .terminal_workspaces
                        .get(&device.id)
                        .cloned()
                        .unwrap_or_default();
                    let is_relay = route_label.contains("中继");
                    workstations.push(DevHostItem {
                        device: device.clone(),
                        route_label: compact_stage_route_label(&route_label),
                        is_relay,
                        workspaces,
                    });
                } else {
                    let reason = if !supported {
                        "当前平台不支持远端终端"
                    } else if !enabled {
                        "对端未启用远程终端"
                    } else if !allowed {
                        "尚未授权本机访问终端"
                    } else {
                        "设备当前离线"
                    };
                    restricted.push(RestrictedHostItem {
                        device: device.clone(),
                        connected: link_ready,
                        reason,
                    });
                }
            }
            (workstations, restricted)
        })
    });

    let workstations = computed(move || partitioned.with(|(ws, _)| ws.clone()));
    let restricted_hosts = computed(move || partitioned.with(|(_, rest)| rest.clone()));

    // Auto-fetch tmux sessions once per online terminal-capable peer without looping.
    let fetched_peers = signal(BTreeSet::<String>::new());
    let eligible_peer_ids = computed(move || {
        workstations.with(|list| list.iter().map(|h| h.device.id.clone()).collect::<Vec<_>>())
    });
    effect(move || {
        let peers = eligible_peer_ids.get();
        for peer in peers {
            let should_fetch = fetched_peers.with_untracked(|seen| !seen.contains(&peer));
            if should_fetch {
                fetched_peers.update(|seen| {
                    seen.insert(peer.clone());
                });
                ui.send(Action::ListTerminalWorkspaces { peer });
            }
        }
    });

    let forwards = computed(move || {
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.forward_rules.clone())
                .unwrap_or_default()
        })
    });
    let serve_rules = computed(move || {
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.serve_rules.clone())
                .unwrap_or_default()
        })
    });
    let serve_master = computed(move || ui.state.with(serve_master_state));

    let columns = computed(move || {
        let w = ui.devices_home.width.get();
        if w >= 1060.0 {
            3u16
        } else if w >= 720.0 {
            2u16
        } else {
            1u16
        }
    });
    let wide_dual = computed(move || ui.devices_home.width.get() >= 860.0);

    let term_sheet_open = signal(false);
    let host_menu_peer = signal(Option::<String>::None);
    let restricted_expanded = signal(false);
    let serve_expanded = signal(false);

    let padding = move || px(if ui.devices_home.width.get() < 780.0 { 14.0 } else { 28.0 });

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.0))
                .bg(p.bg_canvas)
                .child(
                    view()
                        .flex_col()
                        .gap(px(22.0))
                        .px(padding)
                        .py(px(18.0))
                        // Top bar: Server & Dev Workstations + compact Preferred Terminal trigger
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
                                        .gap(px(7.0))
                                        .child(icon_view(UiIcon::Terminal, 16.0, p.text_1))
                                        .child(
                                            text("服务器与开发机")
                                                .text_size(px(14.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text_1),
                                        ),
                                )
                                .child(dynamic(move || {
                                    let current = ui.preferred_terminal.get();
                                    let short = terminal_short_label(&current);
                                    let label = format!("首选终端：{short} ▾");
                                    button()
                                        .accessibility_label(Some(SharedString::from(label.clone())))
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .h(px(control_height(30.0)))
                                        .px(px(11.0))
                                        .rounded_full()
                                        .bg(p.bg_card)
                                        .border_1()
                                        .border_color(p.border)
                                        .hover(|s| s.bg(p.bg_hover))
                                        .on_press(move || term_sheet_open.set(true))
                                        .child(icon_view(UiIcon::Terminal, 13.0, p.text_2))
                                        .child(
                                            text(label)
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        )
                                })),
                        )
                        // Workstation Gallery (Obsidian Rack Cards)
                        .child(when(
                            move || {
                                workstations.with(Vec::is_empty)
                                    && restricted_hosts.with(Vec::is_empty)
                            },
                            move || {
                                empty_state(
                                    "暂无可连接终端的远端设备",
                                    "当网络中有其他成员设备加入并启用远程终端时，会在这里显示工作站卡片。",
                                    p,
                                )
                            },
                        ))
                        .child(when(
                            move || {
                                workstations.with(Vec::is_empty)
                                    && restricted_hosts.with(|r| !r.is_empty())
                            },
                            move || {
                                inline_note(
                                    "当前暂无在线且已启用远程终端的工作站，可展开下方列表查看未启用或离线设备并前往设置。",
                                    Tone::Neutral,
                                    p,
                                )
                            },
                        ))
                        .child(when(
                            move || workstations.with(|rows| !rows.is_empty()),
                            move || {
                                view().grid().grid_cols(columns).gap(px(14.0)).child(each(
                                    workstations,
                                    |item| item.device.id.clone(),
                                    move |item, _| {
                                        workstation_card(ui, item.get(), host_menu_peer, p)
                                    },
                                ))
                            },
                        ))
                        // Dual-Column Lower Area: Port Forward (1.25fr) : Local Serve (1fr)
                        .child(
                            when(wide_dual, move || {
                                view()
                                    .flex_row()
                                    .items_start()
                                    .gap(px(16.0))
                                    .child(
                                        forwards_panel(ui, forwards, p)
                                            .w(px(0.0))
                                            .flex_grow(1.25)
                                            .min_w(px(0.0)),
                                    )
                                    .child(
                                        serve_panel(
                                            ui,
                                            serve_rules,
                                            serve_master,
                                            serve_expanded,
                                            p,
                                        )
                                        .w(px(0.0))
                                        .flex_grow(1.0)
                                        .min_w(px(0.0)),
                                    )
                            })
                            .otherwise(move || {
                                view()
                                    .flex_col()
                                    .items_stretch()
                                    .gap(px(18.0))
                                    .child(forwards_panel(ui, forwards, p).w_full())
                                    .child(
                                        serve_panel(
                                            ui,
                                            serve_rules,
                                            serve_master,
                                            serve_expanded,
                                            p,
                                        )
                                        .w_full(),
                                    )
                            }),
                        )
                        // Footer: Collapsed Bar for Restricted / Offline Devices
                        .child(when(
                            move || restricted_hosts.with(|rows| !rows.is_empty()),
                            move || {
                                restricted_hosts_bar(ui, restricted_hosts, restricted_expanded, p)
                            },
                        )),
                ),
        )
        // Lightweight Preferred Terminal Picker Sheet (avoids pushing page content)
        .child(when(term_sheet_open, move || {
            preferred_terminal_sheet(ui, term_sheet_open, p)
        }))
        // Host Actions & All Sessions Sheet (triggered by [···] or +N overflow pill)
        .child(dynamic(move || {
            host_menu_peer
                .get()
                .map(|peer_id| host_actions_sheet(ui, peer_id, host_menu_peer, p))
        }))
        .into_element()
}

fn preferred_terminal_sheet(
    ui: Ui,
    open: Signal<bool>,
    p: UiPalette,
) -> AnyElement {
    let list = TERM_PREFS.into_iter().enumerate().fold(
        apple_group_card(p),
        |card, (idx, (key, label, _))| {
            let active = computed(move || ui.preferred_terminal.get() == key);
            card.child(dynamic(move || {
                let is_active = active.get();
                button()
                    .accessibility_label(Some(SharedString::from(label)))
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(11.0))
                    .when(idx > 0, |b| b.border_t_1().border_t_color(p.border))
                    .bg(if is_active { p.accent_soft } else { p.bg_card })
                    .hover(|s| s.bg(if is_active { p.accent_soft } else { p.bg_hover }))
                    .on_press(move || {
                        ui.set_preferred_terminal(key.to_owned());
                        open.set(false);
                    })
                    .child(
                        text(label)
                            .text_size(px(13.0))
                            .font_weight(if is_active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_active { p.accent } else { p.text_1 }),
                    )
                    .child(is_active.then(|| icon_view(UiIcon::Check, 15.0, p.accent)))
            }))
        },
    );

    apple_sheet("首选终端应用", 400.0, None, move || open.set(false), p)
        .child(
            text("点击工作站舞台或会话胶囊时，将使用以下方式唤起本地终端。")
                .text_size(px(12.0))
                .text_color(p.text_2),
        )
        .child(list)
        .into_element()
}

fn workstation_card(
    ui: Ui,
    item: DevHostItem,
    host_menu_peer: Signal<Option<String>>,
    p: UiPalette,
) -> AnyElement {
    let peer_id = item.device.id.clone();
    let name = peer_display_name(&item.device);
    let workspaces = item.workspaces.workspaces.clone();
    let first_ws = workspaces.first().cloned();
    let extra_count = workspaces.len().saturating_sub(2);

    let subtitle = if item.workspaces.loading {
        "同步中…".to_owned()
    } else if workspaces.is_empty() {
        "就绪".to_owned()
    } else {
        format!("{} 会话", workspaces.len())
    };

    let stage_target_name = name.clone();
    let stage_first_ws = first_ws.clone();
    let stage_hint = match first_ws.as_deref() {
        Some(ws) => format!("点击续接会话 {ws}"),
        None => "点击打开默认终端".to_owned(),
    };

    let rtt_color = if item.is_relay {
        p.amber
    } else {
        p.terminal_muted
    };

    let led_activity_color = if item.workspaces.error.is_some() {
        p.red
    } else if item.workspaces.loading {
        p.amber
    } else {
        Color::rgba(148, 163, 184, 125)
    };

    let stage_top_clickable = button()
        .accessibility_label(Some(SharedString::from(format!(
            "连接 {name} 终端"
        ))))
        .flex_1()
        .w_full()
        .flex_col()
        .justify_between()
        .items_stretch()
        .bg(Color::TRANSPARENT)
        .hover(|s| s.opacity(0.92))
        .active(|s| s.opacity(0.84))
        .on_press(move || {
            launch_terminal_action(ui, &stage_target_name, stage_first_ws.as_deref());
        })
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .gap(px(8.0))
                .child(
                    text(name.clone())
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.terminal_text),
                )
                .child(
                    text(item.route_label.clone())
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rtt_color),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .child(
                    text(if let Some(err) = item.workspaces.error.as_deref() {
                        crate::sanitize_diagnostic_text(err)
                    } else {
                        stage_hint
                    })
                    .text_size(px(10.5))
                    .text_color(if item.workspaces.error.is_some() {
                        p.amber
                    } else {
                        Color::rgba(148, 163, 184, 165)
                    }),
                ),
        );

    let mut session_keys = view()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(5.0))
        .flex_1()
        .min_w(px(0.0));

    if workspaces.is_empty() {
        let target_default = name.clone();
        session_keys = session_keys.child(
            button()
                .accessibility_label(Some(SharedString::from(format!("打开 {name} 默认终端"))))
                .flex_row()
                .items_center()
                .h(px(24.0))
                .px(px(9.0))
                .rounded(px(8.0))
                .bg(Color::rgba(255, 255, 255, 22))
                .border_1()
                .border_color(Color::rgba(255, 255, 255, 38))
                .hover(|s| s.bg(Color::rgba(255, 255, 255, 36)))
                .on_press(move || launch_terminal_action(ui, &target_default, None))
                .child(
                    text("打开终端")
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.terminal_text),
                ),
        );
    } else {
        for (idx, ws) in workspaces.iter().take(2).enumerate() {
            let ws_open = ws.clone();
            let ws_label = ws.clone();
            let target_peer = name.clone();
            let is_primary = idx == 0;
            let bg = if is_primary {
                Color::rgba(255, 255, 255, 30)
            } else {
                Color::rgba(255, 255, 255, 16)
            };
            let border = if is_primary {
                Color::rgba(255, 255, 255, 48)
            } else {
                Color::rgba(255, 255, 255, 28)
            };
            let mut pill = button()
                .accessibility_label(Some(SharedString::from(format!(
                    "附着会话 {ws_label}"
                ))))
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .h(px(24.0))
                .px(px(9.0))
                .rounded(px(8.0))
                .bg(bg)
                .border_1()
                .border_color(border)
                .hover(|s| s.bg(Color::rgba(255, 255, 255, 42)))
                .on_press(move || launch_terminal_action(ui, &target_peer, Some(&ws_open)));
            if is_primary {
                pill = pill.child(
                    view()
                        .size(px(5.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(p.terminal_ok),
                );
            }
            pill = pill.child(
                text(ws_label)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.terminal_text),
            );
            session_keys = session_keys.child(pill);
        }

        if extra_count > 0 {
            let peer_for_more = peer_id.clone();
            session_keys = session_keys.child(
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "查看其余 {extra_count} 个会话"
                    ))))
                    .flex_row()
                    .items_center()
                    .h(px(24.0))
                    .px(px(7.0))
                    .rounded(px(8.0))
                    .bg(Color::rgba(255, 255, 255, 16))
                    .border_1()
                    .border_color(Color::rgba(255, 255, 255, 28))
                    .hover(|s| s.bg(Color::rgba(255, 255, 255, 32)))
                    .on_press(move || {
                        ui.send(Action::ListTerminalWorkspaces {
                            peer: peer_for_more.clone(),
                        });
                        host_menu_peer.set(Some(peer_for_more.clone()));
                    })
                    .child(
                        text(format!("+{extra_count} ▾"))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.terminal_muted),
                    ),
            );
        }
    }

    let stage_bottom = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .h(px(26.0))
        .child(
            // Bottom-left 3-color hardware LED cluster
            view()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .flex_shrink_0()
                .child(view().size(px(6.0)).rounded_full().bg(p.terminal_ok))
                .child(
                    view()
                        .size(px(6.0))
                        .rounded_full()
                        .bg(if item.is_relay { p.amber } else { p.accent }),
                )
                .child(view().size(px(6.0)).rounded_full().bg(led_activity_color)),
        )
        .child(session_keys);

    let stage = obsidian_stage(p)
        .h(px(114.0))
        .rounded(px(14.0))
        .p(px(11.0))
        .justify_between()
        .gap(px(8.0))
        .child(stage_top_clickable)
        .child(stage_bottom);

    let peer_for_new = peer_id.clone();
    let peer_for_menu = peer_id.clone();

    let footer = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .min_h(px(28.0))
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
                        .bg(p.green),
                )
                .child(
                    text(name.clone())
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(text(subtitle).text_size(px(11.5)).text_color(p.text_3)),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from(format!(
                            "在 {name} 打开新终端"
                        ))))
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .h(px(control_height(28.0)))
                        .px(px(10.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .hover(|s| s.bg(p.bg_hover))
                        .on_press(move || {
                            ui.overlay.set(Some(Overlay::DevNewTerminal {
                                peer: peer_for_new.clone(),
                            }));
                        })
                        .child(
                            text("+ 新终端")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from(format!(
                            "{name} 更多终端操作"
                        ))))
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .h(px(control_height(28.0)))
                        .w(px(control_height(28.0)))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .hover(|s| s.bg(p.bg_hover))
                        .on_press(move || {
                            ui.send(Action::ListTerminalWorkspaces {
                                peer: peer_for_menu.clone(),
                            });
                            host_menu_peer.set(Some(peer_for_menu.clone()));
                        })
                        .child(
                            text("···")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_2),
                        ),
                ),
        );

    view()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .rounded(px(22.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .shadow([raised_pill(3.0)])
        .child(stage)
        .child(footer)
        .into_element()
}

fn host_actions_sheet(
    ui: Ui,
    peer_id: String,
    host_menu_peer: Signal<Option<String>>,
    p: UiPalette,
) -> AnyElement {
    let host_name = ui
        .state
        .with_untracked(|s| ssh_target_for_peer(s, &peer_id));
    let mesh_ip = ui.state.with_untracked(|s| peer_mesh_ipv4(s, &peer_id));

    let peer_for_ws = peer_id.clone();
    let peer_for_sessions = peer_id.clone();
    let workspaces_memo = computed(move || {
        ui.state.with(|s| {
            s.terminal_workspaces
                .get(&peer_for_ws)
                .cloned()
                .unwrap_or_default()
        })
    });

    let sessions_section = dynamic(move || {
        let ws_state = workspaces_memo.get();
        let count = ws_state.workspaces.len();
        let mut card = apple_group_card(p);

        if ws_state.workspaces.is_empty() {
            let empty_msg = if ws_state.loading {
                "正在同步远端会话…"
            } else {
                "暂无常驻 tmux 会话"
            };
            card = card.child(
                apple_list_row(p, false).child(
                    text(empty_msg)
                        .text_size(px(12.5))
                        .text_color(p.text_3),
                ),
            );
        } else {
            for (idx, ws) in ws_state.workspaces.iter().enumerate() {
                let cmd = terminal_launch::ssh_command_string(&host_name, Some(ws));
                let cmd_copy = cmd.clone();
                let target_open = host_name.clone();
                let ws_open = ws.clone();
                let peer_kill = peer_for_sessions.clone();
                let ws_kill = ws.clone();
                let ws_name = ws.clone();

                let mut name_row = view().flex_row().items_center().gap(px(6.0));
                if idx == 0 {
                    name_row = name_row.child(view().size(px(6.0)).rounded_full().bg(p.green));
                }
                name_row = name_row.child(
                    text(ws_name)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                );

                card = card.child(
                    apple_list_row(p, idx > 0)
                        .child(
                            button()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex_col()
                                .items_start()
                                .gap(px(2.0))
                                .bg(Color::TRANSPARENT)
                                .hover(|s| s.opacity(0.8))
                                .on_press(move || {
                                    launch_terminal_action(ui, &target_open, Some(&ws_open));
                                    host_menu_peer.set(None);
                                })
                                .child(name_row)
                                .child(
                                    text(cmd)
                                        .text_size(px(11.0))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .flex_shrink_0()
                                .child(action_button_xs(
                                    "复制",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        set_clipboard(cmd_copy.clone());
                                        ui.show_toast(format!("已复制命令：{cmd_copy}"));
                                    },
                                ))
                                .child(action_button_xs(
                                    "结束",
                                    ButtonVariant::Danger,
                                    p,
                                    move || {
                                        host_menu_peer.set(None);
                                        ui.overlay.set(Some(Overlay::DevKillTmux {
                                            peer: peer_kill.clone(),
                                            workspace: ws_kill.clone(),
                                        }));
                                    },
                                )),
                        ),
                );
            }
        }

        view()
            .flex_col()
            .gap(px(6.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(2.0))
                    .child(
                        text(format!("活跃会话 ({count})"))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_2),
                    ),
            )
            .child(card)
    });

    let peer_default = ui
        .state
        .with_untracked(|s| ssh_target_for_peer(s, &peer_id));
    let peer_copy_cmd = peer_default.clone();
    let peer_refresh = peer_id.clone();
    let peer_device_sheet = peer_id.clone();
    let title = format!("{peer_default} · 终端与会话");

    let mut actions_card = apple_group_card(p)
        .child(
            button()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(14.0))
                .py(px(11.0))
                .bg(p.bg_card)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    launch_terminal_action(ui, &peer_default, None);
                    host_menu_peer.set(None);
                })
                .child(
                    text("打开默认终端")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(icon_view(UiIcon::Terminal, 15.0, p.text_2)),
        )
        .child(
            button()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(14.0))
                .py(px(11.0))
                .border_t_1()
                .border_t_color(p.border)
                .bg(p.bg_card)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    let cmd = terminal_launch::ssh_command_string(&peer_copy_cmd, None);
                    set_clipboard(cmd.clone());
                    ui.show_toast(format!("已复制 SSH 命令：{cmd}"));
                    host_menu_peer.set(None);
                })
                .child(
                    text("复制 SSH 命令")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(icon_view(UiIcon::Copy, 15.0, p.text_2)),
        );

    if let Some(ip) = mesh_ip {
        let ip_copy = ip.clone();
        actions_card = actions_card.child(
            button()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(14.0))
                .py(px(11.0))
                .border_t_1()
                .border_t_color(p.border)
                .bg(p.bg_card)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    set_clipboard(ip_copy.clone());
                    ui.show_toast(format!("已复制内网 IP：{ip_copy}"));
                    host_menu_peer.set(None);
                })
                .child(
                    text("复制内网 IP")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(text(ip).text_size(px(12.0)).text_color(p.text_3)),
        );
    }

    actions_card = actions_card
        .child(
            button()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(14.0))
                .py(px(11.0))
                .border_t_1()
                .border_t_color(p.border)
                .bg(p.bg_card)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    ui.send(Action::ListTerminalWorkspaces {
                        peer: peer_refresh.clone(),
                    });
                    ui.show_toast("正在刷新远端会话列表…".into());
                })
                .child(
                    text("刷新会话列表")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(icon_view(UiIcon::Refresh, 15.0, p.text_2)),
        )
        .child(
            button()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(14.0))
                .py(px(11.0))
                .border_t_1()
                .border_t_color(p.border)
                .bg(p.bg_card)
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || {
                    host_menu_peer.set(None);
                    ui.overlay.set(Some(Overlay::DeviceSheet {
                        id: peer_device_sheet.clone(),
                        governance: false,
                    }));
                })
                .child(
                    text("设备选项与权限")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.accent),
                )
                .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
        );

    apple_sheet(title, 460.0, None, move || host_menu_peer.set(None), p)
        .child(sessions_section)
        .child(actions_card)
        .into_element()
}

fn restricted_hosts_bar(
    ui: Ui,
    restricted: Memo<Vec<RestrictedHostItem>>,
    expanded: Signal<bool>,
    p: UiPalette,
) -> View {
    let toggle_bar = dynamic(move || {
        let count = restricted.with(Vec::len);
        let is_open = expanded.get();
        let summary = format!("另有 {count} 台设备未启用远程终端");
        button()
            .accessibility_label(Some(SharedString::from(summary.clone())))
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .px(px(14.0))
            .py(px(11.0))
            .rounded(px(14.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .hover(|s| s.bg(p.bg_subtle))
            .on_press(move || expanded.update(|v| *v = !*v))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(view().size(px(7.0)).rounded_full().bg(p.dot_offline))
                    .child(
                        text(summary)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    ),
            )
            .child(
                text(if is_open { "收起 ▴" } else { "查看 ▾" })
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_3),
            )
    });

    let expanded_list = when(expanded, move || {
        apple_group_card(p).child(each(
            restricted,
            |item| item.device.id.clone(),
            move |item, idx| {
                let row = item.get();
                let peer_id = row.device.id.clone();
                let name = peer_display_name(&row.device);
                let dot_color = if row.connected {
                    p.amber
                } else {
                    p.dot_offline
                };
                apple_list_row(p, false)
                    .border_t(move || px(if idx.get() == 0 { 0.0 } else { 1.0 }))
                    .border_color(p.border)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(view().size(px(7.0)).rounded_full().bg(dot_color))
                                    .child(
                                        text(name)
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_2),
                                    ),
                            )
                            .child(text(row.reason).text_size(px(11.5)).text_color(p.text_3)),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .flex_shrink_0()
                            .child(action_button_xs(
                                "设备选项 ›",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    ui.overlay.set(Some(Overlay::DeviceSheet {
                                        id: peer_id.clone(),
                                        governance: false,
                                    }));
                                },
                            ))
                            .child(action_button_xs(
                                "服务设置",
                                ButtonVariant::Ghost,
                                p,
                                move || {
                                    ui.overlay.set(Some(Overlay::Settings(
                                        SettingsSheetPage::LocalServices,
                                    )));
                                },
                            )),
                    )
            },
        ))
    });

    view()
        .flex_col()
        .gap(px(8.0))
        .child(toggle_bar)
        .child(expanded_list)
}

fn forwards_panel(
    ui: Ui,
    forwards: Memo<Vec<ForwardRuleSummary>>,
    p: UiPalette,
) -> View {
    let header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            text("端口转发")
                .text_size(px(14.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
        .child(action_button_sm(
            "+ 添加转发",
            ButtonVariant::Soft,
            p,
            move || ui.overlay.set(Some(Overlay::DevAddForward)),
        ));

    let list = apple_group_card(p)
        .child(when(
            move || forwards.with(Vec::is_empty),
            move || {
                apple_list_row(p, false).child(
                    text("尚未创建端口转发 · 可将远端数据库或开发服务映射到本机端口")
                        .text_size(px(12.5))
                        .text_color(p.text_3),
                )
            },
        ))
        .child(each(
            forwards,
            |r| r.id.clone(),
            move |rule, idx| {
                let rule = rule.get();
                let id_stop = rule.id.clone();
                let bind_copy = rule.bind_addr.clone();
                let local_pill = format_bind_endpoint(&rule.bind_addr);
                let peer_label = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &rule.peer.to_string()));
                let remote_pill = format_remote_endpoint(&peer_label, &rule.target);
                let is_udp = rule.protocol.eq_ignore_ascii_case("udp");

                let mut endpoint_row = view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0));
                if is_udp {
                    endpoint_row = endpoint_row.child(badge("UDP", Tone::Amber, p));
                }
                endpoint_row = endpoint_row
                    .child(
                        view()
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .bg(p.accent_soft)
                            .border_1()
                            .border_color(p.accent_border)
                            .child(
                                text(local_pill)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent_ink),
                            ),
                    )
                    .child(text("→").text_size(px(12.0)).text_color(p.text_3))
                    .child(
                        view()
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                text(remote_pill)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            ),
                    );

                apple_list_row(p, false)
                    .border_t(move || px(if idx.get() == 0 { 0.0 } else { 1.0 }))
                    .border_color(p.border)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(3.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(endpoint_row)
                            .child(
                                text("后台监听中 · 实际可达性取决于对端服务与白名单")
                                    .text_size(px(11.0))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .flex_shrink_0()
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from(format!(
                                        "复制地址 {}",
                                        bind_copy
                                    ))))
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .h(px(control_height(25.0)))
                                    .px(px(8.0))
                                    .rounded(px(RADIUS_SM))
                                    .bg(p.bg_subtle)
                                    .border_1()
                                    .border_color(p.border)
                                    .hover(|s| s.bg(p.bg_hover))
                                    .on_press(move || {
                                        set_clipboard(bind_copy.clone());
                                        ui.show_toast(format!("已复制本机地址 {bind_copy}"));
                                    })
                                    .child(icon_view(UiIcon::Copy, 12.0, p.text_2))
                                    .child(
                                        text("复制")
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_2),
                                    ),
                            )
                            .child(action_button_xs(
                                "停止",
                                ButtonVariant::Danger,
                                p,
                                move || {
                                    ui.send(Action::StopForward {
                                        id: id_stop.clone(),
                                    });
                                },
                            )),
                    )
            },
        ));

    view().flex_col().gap(px(10.0)).child(header).child(list)
}

fn serve_panel(
    ui: Ui,
    serve_rules: Memo<Vec<ServeRuleSummary>>,
    serve_master: Memo<ServeMasterState>,
    serve_expanded: Signal<bool>,
    p: UiPalette,
) -> View {
    let header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    text("本机开放端口")
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(ios_switch(
                    Some(SharedString::from("本机开放端口总开关")),
                    move || serve_master.get().effective_enabled(),
                    false,
                    true,
                    move |next| {
                        let current = serve_master.get_untracked();
                        ui.send(Action::SetLocalServiceEnabled {
                            service: AclService::TcpForward,
                            enabled: next,
                        });
                        if current.has_udp_rules || current.udp_enabled != next {
                            ui.send(Action::SetLocalServiceEnabled {
                                service: AclService::UdpForward,
                                enabled: next,
                            });
                        }
                        ui.show_toast(if next {
                            "已开启本机开放端口总开关（按白名单放行）".into()
                        } else {
                            "已关闭本机开放端口总开关（恢复默认零暴露）".into()
                        });
                    },
                    p,
                )),
        )
        .child(action_button_sm(
            "+ 暴露端口",
            ButtonVariant::Soft,
            p,
            move || ui.overlay.set(Some(Overlay::DevAddServe)),
        ));

    let body = dynamic(move || {
        let master_on = serve_master.get().effective_enabled();
        let rules = serve_rules.get();
        let count = rules.len();

        if count == 0 {
            return apple_group_card(p)
                .child(
                    apple_list_row(p, false)
                        .child(
                            text(if master_on {
                                "总开关已开启 · 尚未添加白名单端口，默认零暴露"
                            } else {
                                "默认零暴露 · 未对外开放任何本机端口"
                            })
                            .text_size(px(12.5))
                            .text_color(p.text_3),
                        )
                        .child(badge("0 规则", Tone::Neutral, p)),
                )
                .into_element();
        }

        let expanded = serve_expanded.get();
        if !master_on && !expanded {
            return apple_group_card(p)
                .child(
                    button()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .py(px(12.0))
                        .bg(p.bg_card)
                        .hover(|s| s.bg(p.bg_subtle))
                        .on_press(move || serve_expanded.set(true))
                        .child(
                            text(format!("默认零暴露 · {count} 条白名单规则待命"))
                                .text_size(px(12.5))
                                .text_color(p.text_2),
                        )
                        .child(
                            text("查看 ›")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.accent),
                        ),
                )
                .into_element();
        }

        let mut card = apple_group_card(p);
        if !master_on {
            card = card.child(
                button()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .bg(p.bg_subtle)
                    .border_b_1()
                    .border_b_color(p.border)
                    .on_press(move || serve_expanded.set(false))
                    .child(
                        text("总开关关闭 · 可预先编辑白名单，开启总开关后生效")
                            .text_size(px(11.5))
                            .text_color(p.text_2),
                    )
                    .child(
                        text("收起 ▴")
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_3),
                    ),
            );
        }

        let list_wrap = rules.into_iter().enumerate().fold(
            view().flex_col().when(!master_on, |v| v.opacity(0.62)),
            |col, (idx, rule)| {
                let id_toggle = rule.id.clone();
                let id_rm = rule.id.clone();
                let rule_enabled = rule.enabled;
                let proto_label = match rule.protocol {
                    ServeRuleProtocol::Tcp => "TCP",
                    ServeRuleProtocol::Udp => "UDP",
                    ServeRuleProtocol::WebTcp => "WEB",
                };
                let port_pill = format!(":{}", rule.target.port());
                let note = if rule.name.trim().is_empty() {
                    rule.target.to_string()
                } else {
                    rule.name.clone()
                };
                let active_visual = master_on && rule_enabled;

                let peer_names: Vec<String> = ui.state.with_untracked(|s| {
                    rule.allowed_peers
                        .iter()
                        .map(|peer_id| crate::peer_label(&s.devices, &peer_id.to_string()))
                        .collect()
                });

                let mut chips = view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.0))
                    .child(text("允许：").text_size(px(11.5)).text_color(p.text_3));
                if peer_names.is_empty() {
                    chips = chips.child(badge("未授权设备", Tone::Amber, p));
                } else {
                    for peer_name in peer_names {
                        chips = chips.child(
                            view()
                                .px(px(8.0))
                                .py(px(1.5))
                                .rounded_full()
                                .bg(p.bg_subtle)
                                .border_1()
                                .border_color(p.border)
                                .child(
                                    text(peer_name)
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_2),
                                ),
                        );
                    }
                }

                let acl_service = match rule.protocol {
                    ServeRuleProtocol::Udp => AclService::UdpForward,
                    ServeRuleProtocol::Tcp | ServeRuleProtocol::WebTcp => AclService::TcpForward,
                };
                let (has_local_acl, svc_master_on, missing_acl_peers) = ui.state.with(|s| {
                    local_service_acl_gaps(s, acl_service, &rule.allowed_peers)
                });
                let needs_acl_sync = rule_enabled
                    && has_local_acl
                    && !rule.allowed_peers.is_empty()
                    && (!svc_master_on || !missing_acl_peers.is_empty());
                let acl_gap_row = needs_acl_sync.then(|| {
                    let missing_count = missing_acl_peers.len();
                    let gap_text = if !svc_master_on && missing_count > 0 {
                        format!(
                            "转发总开关未开启，且 {missing_count} 台设备尚未在服务 ACL 放行"
                        )
                    } else if !svc_master_on {
                        "对应协议的本机转发总开关尚未开启".to_owned()
                    } else {
                        format!("{missing_count} 台设备尚未在本机转发服务 ACL 放行")
                    };
                    let peers_to_sync = missing_acl_peers.clone();
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .pt(px(2.0))
                        .child(badge(gap_text, Tone::Amber, p))
                        .child(action_button_xs(
                            "一键同步放行权限",
                            ButtonVariant::Soft,
                            p,
                            move || {
                                if !svc_master_on {
                                    ui.send(Action::SetLocalServiceEnabled {
                                        service: acl_service,
                                        enabled: true,
                                    });
                                }
                                for peer in &peers_to_sync {
                                    ui.send(Action::SetLocalServicePeerRule {
                                        service: acl_service,
                                        peer: *peer,
                                        allowed: true,
                                    });
                                }
                                ui.show_toast("已同步开启本机转发权限并放行对应设备".into());
                            },
                        ))
                });

                col.child(
                    apple_list_row(p, idx > 0)
                        .child(
                            view()
                                .flex_col()
                                .gap(px(5.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(badge(
                                            proto_label,
                                            if active_visual {
                                                Tone::Blue
                                            } else {
                                                Tone::Neutral
                                            },
                                            p,
                                        ))
                                        .child(
                                            view()
                                                .px(px(7.0))
                                                .py(px(1.5))
                                                .rounded(px(6.0))
                                                .bg(if active_visual {
                                                    p.accent_soft
                                                } else {
                                                    p.bg_subtle
                                                })
                                                .border_1()
                                                .border_color(if active_visual {
                                                    p.accent_border
                                                } else {
                                                    p.border
                                                })
                                                .child(
                                                    text(port_pill)
                                                        .text_size(px(12.0))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(if active_visual {
                                                            p.accent_ink
                                                        } else {
                                                            p.text_2
                                                        }),
                                                ),
                                        )
                                        .child(
                                            text(note)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        ),
                                )
                                .child(chips)
                                .child(acl_gap_row),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .flex_shrink_0()
                                .child(ios_switch(
                                    Some(SharedString::from("开关该白名单规则")),
                                    move || rule_enabled,
                                    !master_on,
                                    false,
                                    move |next| {
                                        ui.send(Action::SetServeRuleEnabled {
                                            id: id_toggle.clone(),
                                            enabled: next,
                                        });
                                    },
                                    p,
                                ))
                                .child(action_button_xs(
                                    "移除",
                                    ButtonVariant::Danger,
                                    p,
                                    move || {
                                        ui.send(Action::RemoveServeRule { id: id_rm.clone() });
                                    },
                                )),
                        ),
                )
            },
        );

        card.child(list_wrap).into_element()
    });

    view()
        .flex_col()
        .gap(px(10.0))
        .child(header)
        .child(body)
        .child(
            text("此列表通过 MioCube 免虚拟网卡安全转发本机 127.0.0.1 端口；若需对方直接通过虚拟私网 IP (100.64.x.y) 访问任意端口，请在「私网」配置入站规则。")
                .text_size(px(11.5))
                .text_color(p.text_3),
        )
}

pub(crate) fn render_new_terminal_sheet(ui: Ui, peer: String, p: UiPalette) -> AnyElement {
    let target_name = ui
        .state
        .with_untracked(|s| ssh_target_for_peer(s, &peer));
    let draft = signal(String::new());

    let peer_for_refresh = peer.clone();
    let target_for_submit = target_name.clone();
    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let raw = draft.get_untracked();
        let trimmed = raw.trim();
        let ws_opt = (!trimmed.is_empty()).then_some(trimmed);
        launch_terminal_action(ui, &target_for_submit, ws_opt);
        if ws_opt.is_some() {
            ui.send(Action::ListTerminalWorkspaces {
                peer: peer_for_refresh.clone(),
            });
        }
        ui.close_overlay();
    });

    let submit_enter = submit.clone();
    let submit_btn = submit.clone();
    let preview_target = target_name.clone();

    apple_sheet(
        format!("{target_name} · 新终端"),
        480.0,
        None,
        move || ui.close_overlay(),
        p,
    )
    .child(
        apple_group_card(p).child(
            view()
                .flex_col()
                .gap(px(8.0))
                .p(px(14.0))
                .child(
                    text("会话名称（留空直接打开默认 Shell）")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(sheet_input(
                    "会话名称",
                    "例如 dev / build（留空即默认 Shell）",
                    draft,
                    true,
                    Some(submit_enter),
                    p,
                ))
                .child(
                    text("填写名称后将创建或附着后台常驻 tmux 会话，关闭本地终端窗口不会中断远端进程。")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ),
        ),
    )
    .child(
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(9.0))
            .rounded(px(10.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .child(
                text(move || {
                    let raw = draft.get();
                    let trimmed = raw.trim();
                    let ws = (!trimmed.is_empty()).then_some(trimmed);
                    terminal_launch::ssh_command_string(&preview_target, ws)
                })
                .text_size(px(12.0))
                .text_color(p.text_2),
            ),
    )
    .child(
        view()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(action_button(
                "取消",
                ButtonVariant::Secondary,
                true,
                move || ui.close_overlay(),
                p,
            ))
            .child(dynamic(move || {
                let has_name = draft.with(|v| !v.trim().is_empty());
                let label = if has_name { "创建并打开" } else { "打开终端" };
                let go = submit_btn.clone();
                action_button(label, ButtonVariant::Primary, true, move || go(), p)
            })),
    )
    .into_element()
}

pub(crate) fn render_kill_tmux_sheet(
    ui: Ui,
    peer: String,
    workspace: String,
    p: UiPalette,
) -> AnyElement {
    let host_name = ui
        .state
        .with_untracked(|s| ssh_target_for_peer(s, &peer));
    let peer_confirm = peer.clone();
    let ws_confirm = workspace.clone();

    apple_sheet(
        format!("结束远端会话 · {host_name}"),
        420.0,
        None,
        move || ui.close_overlay(),
        p,
    )
    .child(
        view()
            .flex_col()
            .gap(px(6.0))
            .px(px(14.0))
            .py(px(12.0))
            .rounded(px(12.0))
            .bg(p.red_soft)
            .border_1()
            .border_color(p.red_border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon_view(UiIcon::Warning, 15.0, p.red))
                    .child(
                        text(format!("即将终止会话「{workspace}」"))
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.red_ink),
                    ),
            )
            .child(
                text("· 关闭本地终端窗口仅断开连接（detach），远端会话会继续在后台运行。")
                    .text_size(px(12.0))
                    .text_color(p.red_ink),
            )
            .child(
                text(format!(
                    "· 确认后将终止远端 tmux 会话「{workspace}」内所有窗口及正在运行的进程，且无法恢复。"
                ))
                .text_size(px(12.0))
                .text_color(p.red_ink),
            ),
    )
    .child(
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                action_button(
                    "保留会话",
                    ButtonVariant::Secondary,
                    true,
                    move || ui.close_overlay(),
                    p,
                )
                .flex_1(),
            )
            .child(
                action_button(
                    "确认结束",
                    ButtonVariant::Danger,
                    true,
                    move || {
                        ui.send(Action::EndTerminalWorkspace {
                            peer: peer_confirm.clone(),
                            workspace: ws_confirm.clone(),
                        });
                        ui.show_toast(format!("已请求结束会话 {ws_confirm}"));
                        ui.close_overlay();
                    },
                    p,
                )
                .flex_1(),
            ),
    )
    .into_element()
}

pub(crate) fn render_add_forward_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let initial_peer = ui.state.with_untracked(|s| {
        let mut fallback = None;
        for d in s.devices.iter().filter(|d| !d.own) {
            if d.id.parse::<NodeId>().is_ok() {
                if fallback.is_none() {
                    fallback = Some(d.id.clone());
                }
                let (_, connected, _) = crate::devices_v3::device_connection(s, d);
                if connected {
                    return d.id.clone();
                }
            }
        }
        fallback.unwrap_or_default()
    });
    let initial_local_port = ui.state.with_untracked(|s| {
        let existing = s
            .host_features
            .as_ref()
            .and_then(|f| f.forward_rules.as_deref())
            .unwrap_or(&[]);
        suggest_local_port(existing, 15432).to_string()
    });

    let selected_peer = signal(initial_peer);
    let protocol = signal(ForwardProtocol::Tcp);
    let remote_port = signal(String::from("5432"));
    let local_port = signal(initial_local_port);
    let error = signal(Option::<String>::None);

    let remote_devices = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own && d.id.parse::<NodeId>().is_ok())
                .map(|d| {
                    let (_, connected, _) = crate::devices_v3::device_connection(s, d);
                    (d.id.clone(), peer_display_name(d), connected)
                })
                .collect::<Vec<_>>()
        })
    });

    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let peer_raw = selected_peer.get_untracked();
        let Ok(peer) = peer_raw.parse::<NodeId>() else {
            error.set(Some("请先选择一台有效的目标设备。".into()));
            return;
        };
        let rport_str = remote_port.get_untracked();
        let Ok(rport) = rport_str.trim().parse::<u16>() else {
            error.set(Some("远端端口需为 1–65535 之间的整数。".into()));
            return;
        };
        if rport == 0 {
            error.set(Some("远端端口需为 1–65535 之间的整数。".into()));
            return;
        }
        let lport_str = local_port.get_untracked();
        let Ok(lport) = lport_str.trim().parse::<u16>() else {
            error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
            return;
        };
        if lport == 0 {
            error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
            return;
        }
        let proto = protocol.get_untracked();
        let peer_name = ui
            .state
            .with_untracked(|s| crate::peer_label(&s.devices, &peer.to_string()));
        ui.send(Action::StartForward {
            peer,
            bind_addr: format!("127.0.0.1:{lport}"),
            target: format!("127.0.0.1:{rport}"),
            protocol: proto,
        });
        ui.show_toast(format!(
            "已添加转发 localhost:{lport} → {peer_name}:{rport}"
        ));
        error.set(None);
        ui.close_overlay();
    });

    let submit_remote = submit.clone();
    let submit_local = submit.clone();
    let submit_btn = submit.clone();

    let peer_picker = dynamic(move || {
        let devices = remote_devices.get();
        let current = selected_peer.get();
        if devices.is_empty() {
            return text("当前网络暂无可选的远端设备。")
                .text_size(px(12.0))
                .text_color(p.text_3)
                .into_element();
        }
        devices
            .into_iter()
            .fold(
                view().flex_row().flex_wrap().gap(px(6.0)),
                |row, (id, label, connected)| {
                    let active = current == id;
                    let id_set = id.clone();
                    row.child(
                        button()
                            .accessibility_label(Some(SharedString::from(label.clone())))
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .h(px(control_height(28.0)))
                            .px(px(10.0))
                            .rounded_full()
                            .border_1()
                            .border_color(if active { p.accent } else { p.border })
                            .bg(if active { p.accent_soft } else { p.bg_subtle })
                            .hover(|s| s.bg(if active { p.accent_soft } else { p.bg_hover }))
                            .on_press(move || {
                                selected_peer.set(id_set.clone());
                                error.set(None);
                            })
                            .child(view().size(px(6.0)).rounded_full().bg(if connected {
                                p.green
                            } else {
                                p.dot_offline
                            }))
                            .child(
                                text(label)
                                    .text_size(px(12.0))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if active { p.accent } else { p.text_1 }),
                            ),
                    )
                },
            )
            .into_element()
    });

    let proto_seg = dynamic(move || {
        let current = protocol.get();
        view().w(px(160.0)).child(
            apple_seg_bar(p)
                .child(apple_seg_item(
                    "TCP",
                    current == ForwardProtocol::Tcp,
                    move || protocol.set(ForwardProtocol::Tcp),
                    p,
                ))
                .child(apple_seg_item(
                    "UDP",
                    current == ForwardProtocol::Udp,
                    move || protocol.set(ForwardProtocol::Udp),
                    p,
                )),
        )
    });

    let port_conflict_hint = dynamic(move || {
        let port_str = local_port.get();
        let Ok(lport) = port_str.trim().parse::<u16>() else {
            return None;
        };
        let collides = ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.forward_rules.as_ref())
                .is_some_and(|rules| {
                    rules.iter().any(|r| {
                        r.bind_addr
                            .parse::<std::net::SocketAddr>()
                            .is_ok_and(|addr| addr.port() == lport)
                    })
                })
        });
        collides.then(|| {
            inline_note(
                format!("本机端口 :{lport} 已被现有转发规则占用，请换一个可用端口。"),
                Tone::Amber,
                p,
            )
        })
    });

    apple_sheet("新建端口转发", 480.0, None, move || ui.close_overlay(), p)
        .child(
            apple_group_card(p)
                .child(
                    view()
                        .flex_col()
                        .gap(px(8.0))
                        .px(px(14.0))
                        .py(px(12.0))
                        .child(
                            text("目标设备")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(peer_picker),
                )
                .child(
                    apple_list_row(p, true)
                        .child(
                            text("传输协议")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(proto_seg),
                )
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    text("远端端口")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("目标主机 127.0.0.1 的服务端口")
                                        .text_size(px(11.0))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(
                            sheet_input(
                                "远端端口",
                                "1–65535",
                                remote_port,
                                false,
                                Some(submit_remote),
                                p,
                            )
                            .w(px(136.0)),
                        ),
                )
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    text("本机端口")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("绑定本机 127.0.0.1 监听")
                                        .text_size(px(11.0))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(
                            sheet_input(
                                "本机端口",
                                "1–65535",
                                local_port,
                                false,
                                Some(submit_local),
                                p,
                            )
                            .w(px(136.0)),
                        ),
                ),
        )
        .child(port_conflict_hint)
        .child(dynamic(move || {
            error.get().map(|err| inline_note(err, Tone::Red, p))
        }))
        .child(
            text("转发由本机后台服务托管；本地绑定成功不代表远端端口已开放或已授权。")
                .text_size(px(11.5))
                .text_color(p.text_3),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(action_button(
                    "取消",
                    ButtonVariant::Secondary,
                    true,
                    move || ui.close_overlay(),
                    p,
                ))
                .child(action_button(
                    "创建并开始监听",
                    ButtonVariant::Primary,
                    true,
                    move || submit_btn(),
                    p,
                )),
        )
        .into_element()
}

pub(crate) fn render_add_serve_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let protocol = signal(ForwardProtocol::Tcp);
    let local_port = signal(String::from("3000"));
    let note = signal(String::new());
    // Explicit least-privilege default: start with NO peers selected.
    let selected_peers = signal(BTreeSet::<NodeId>::new());
    let sync_acl = signal(true);
    let error = signal(Option::<String>::None);

    let member_peers = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| {
                    let id = d.id.parse::<NodeId>().ok()?;
                    Some((id, peer_display_name(d)))
                })
                .collect::<Vec<_>>()
        })
    });
    let acl_gap_info = computed(move || {
        let proto = protocol.get();
        let svc = match proto {
            ForwardProtocol::Tcp => AclService::TcpForward,
            ForwardProtocol::Udp => AclService::UdpForward,
        };
        let chosen: Vec<NodeId> = selected_peers.with(|set| set.iter().copied().collect());
        ui.state.with(|s| {
            let (_, master_on, missing_peers) = local_service_acl_gaps(s, svc, &chosen);
            (proto, master_on, missing_peers.len())
        })
    });

    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let port_str = local_port.get_untracked();
        let Ok(port) = port_str.trim().parse::<u16>() else {
            error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
            return;
        };
        if port == 0 {
            error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
            return;
        }
        let allowed_peers: Vec<NodeId> = member_peers.with_untracked(|peers| {
            selected_peers.with_untracked(|chosen| {
                peers
                    .iter()
                    .filter(|(id, _)| chosen.contains(id))
                    .map(|(id, _)| *id)
                    .collect()
            })
        });
        if allowed_peers.is_empty() {
            error.set(Some("请至少勾选 1 台允许访问的设备。".into()));
            return;
        }
        let proto = protocol.get_untracked();
        let svc = match proto {
            ForwardProtocol::Tcp => AclService::TcpForward,
            ForwardProtocol::Udp => AclService::UdpForward,
        };
        let should_sync = sync_acl.get_untracked();
        let (_, master_on, missing_peers) = ui
            .state
            .with_untracked(|s| local_service_acl_gaps(s, svc, &allowed_peers));
        let target = format!("{}://127.0.0.1:{port}", proto.as_str());
        let label_raw = note.get_untracked().trim().to_owned();
        let count = allowed_peers.len();
        let synced_acl = should_sync && (!master_on || !missing_peers.is_empty());
        ui.send(Action::AddServeRule {
            target,
            label: (!label_raw.is_empty()).then_some(label_raw),
            allowed_peers,
        });
        if should_sync {
            if !master_on {
                ui.send(Action::SetLocalServiceEnabled {
                    service: svc,
                    enabled: true,
                });
            }
            for peer in missing_peers {
                ui.send(Action::SetLocalServicePeerRule {
                    service: svc,
                    peer,
                    allowed: true,
                });
            }
        }
        if synced_acl {
            ui.show_toast(format!(
                "已添加开放端口 :{port}（授权 {count} 台设备并同步补齐本机转发权限）"
            ));
        } else {
            ui.show_toast(format!("已添加开放端口 :{port}（授权 {count} 台设备）"));
        }
        error.set(None);
        ui.close_overlay();
    });

    let submit_port = submit.clone();
    let submit_note = submit.clone();
    let submit_btn = submit.clone();

    let proto_seg = dynamic(move || {
        let current = protocol.get();
        view().w(px(160.0)).child(
            apple_seg_bar(p)
                .child(apple_seg_item(
                    "TCP",
                    current == ForwardProtocol::Tcp,
                    move || protocol.set(ForwardProtocol::Tcp),
                    p,
                ))
                .child(apple_seg_item(
                    "UDP",
                    current == ForwardProtocol::Udp,
                    move || protocol.set(ForwardProtocol::Udp),
                    p,
                )),
        )
    });

    let peer_multi_picker = dynamic(move || {
        let peers = member_peers.get();
        let chosen = selected_peers.get();
        if peers.is_empty() {
            return text("当前网络暂无其他成员设备，无法添加放行白名单。")
                .text_size(px(12.0))
                .text_color(p.text_3)
                .into_element();
        }
        peers
            .into_iter()
            .fold(
                view().flex_row().flex_wrap().gap(px(6.0)),
                |row, (id, label)| {
                    let active = chosen.contains(&id);
                    let mut pill = button()
                        .accessibility_label(Some(SharedString::from(format!(
                            "允许 {label} 访问"
                        ))))
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .h(px(control_height(28.0)))
                        .px(px(10.0))
                        .rounded_full()
                        .border_1()
                        .border_color(if active { p.accent } else { p.border })
                        .bg(if active { p.accent_soft } else { p.bg_subtle })
                        .hover(|s| s.bg(if active { p.accent_soft } else { p.bg_hover }))
                        .on_press(move || {
                            selected_peers.update(|set| {
                                if !set.remove(&id) {
                                    set.insert(id);
                                }
                            });
                            error.set(None);
                        });
                    if active {
                        pill = pill.child(icon_view(UiIcon::Check, 12.0, p.accent));
                    }
                    pill = pill.child(
                        text(label)
                            .text_size(px(12.0))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if active { p.accent } else { p.text_1 }),
                    );
                    row.child(pill)
                },
            )
            .into_element()
    });

    apple_sheet(
        "本机开放端口（白名单）",
        480.0,
        None,
        move || ui.close_overlay(),
        p,
    )
    .child(
        apple_group_card(p)
            .child(
                apple_list_row(p, false)
                    .child(
                        text("传输协议")
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(proto_seg),
            )
            .child(
                apple_list_row(p, true)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                text("本机端口")
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text("仅暴露 127.0.0.1 回环端口")
                                    .text_size(px(11.0))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child(
                        sheet_input(
                            "本机端口",
                            "1–65535",
                            local_port,
                            true,
                            Some(submit_port),
                            p,
                        )
                        .w(px(136.0)),
                    ),
            )
            .child(
                apple_list_row(p, true)
                    .child(
                        text("服务备注")
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(
                        sheet_input(
                            "服务备注",
                            "如 Dev API / Storybook",
                            note,
                            false,
                            Some(submit_note),
                            p,
                        )
                        .w(px(210.0)),
                    ),
            )
            .child(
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
                            .child(
                                text("允许访问的设备")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(dynamic(move || {
                                let count = selected_peers.with(BTreeSet::len);
                                if count == 0 {
                                    badge("请至少勾选 1 台", Tone::Amber, p)
                                } else {
                                    badge(format!("已选 {count} 台"), Tone::Blue, p)
                                }
                            })),
                    )
                    .child(peer_multi_picker),
            ),
    )
    .child(dynamic(move || {
        let (proto, master_on, missing_count) = acl_gap_info.get();
        let proto_name = match proto {
            ForwardProtocol::Tcp => "TCP",
            ForwardProtocol::Udp => "UDP",
        };
        if !master_on || missing_count > 0 {
            let detail = if !master_on && missing_count > 0 {
                format!(
                    "本机 {proto_name} 转发总开关关闭，且有 {missing_count} 台所选设备尚未在服务 ACL 放行；开启后保存时将一并补齐。"
                )
            } else if !master_on {
                format!(
                    "本机 {proto_name} 转发总开关当前关闭；开启后保存时将自动打开总开关并立即生效。"
                )
            } else {
                format!(
                    "有 {missing_count} 台所选设备尚未在本机 {proto_name} 端口转发服务中放行；开启后保存时将自动补齐权限。"
                )
            };
            apple_group_card(p)
                .child(
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    text(format!(
                                        "同步开启本机 {proto_name} 端口转发服务并放行所选设备"
                                    ))
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                                )
                                .child(text(detail).text_size(px(11.5)).text_color(p.text_2)),
                        )
                        .child(ios_switch(
                            Some(SharedString::from("同步补齐本机端口转发服务权限")),
                            move || sync_acl.get(),
                            false,
                            true,
                            move |next| sync_acl.set(next),
                            p,
                        )),
                )
                .into_element()
        } else if !selected_peers.with(BTreeSet::is_empty) {
            inline_note(
                format!(
                    "本机 {proto_name} 转发总开关与所选设备的服务放行均已就绪，保存后立即生效。"
                ),
                Tone::Green,
                p,
            )
            .into_element()
        } else {
            inline_note(
                format!(
                    "本机 {proto_name} 转发总开关已开启，勾选设备并保存时将自动校验并补齐服务放行权限。"
                ),
                Tone::Blue,
                p,
            )
            .into_element()
        }
    }))
    .child(when(
        move || selected_peers.with(BTreeSet::is_empty),
        move || {
            text("遵循最小权限原则：请逐台勾选允许访问的设备，未勾选设备时无法提交。")
                .text_size(px(11.5))
                .text_color(p.text_3)
        },
    ))
    .child(dynamic(move || {
        error.get().map(|err| inline_note(err, Tone::Red, p))
    }))
    .child(
        text("此列表通过 MioCube 免虚拟网卡安全转发本机 127.0.0.1 端口；若需对方直接通过虚拟私网 IP (100.64.x.y) 访问任意端口，请在「私网」配置入站规则。")
            .text_size(px(11.5))
            .text_color(p.text_3),
    )
    .child(
        view()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(action_button(
                "取消",
                ButtonVariant::Secondary,
                true,
                move || ui.close_overlay(),
                p,
            ))
            .child(
                action_button(
                    "保存白名单规则",
                    ButtonVariant::Primary,
                    true,
                    move || submit_btn(),
                    p,
                )
                .disabled(move || selected_peers.with(BTreeSet::is_empty)),
            ),
    )
    .into_element()
}

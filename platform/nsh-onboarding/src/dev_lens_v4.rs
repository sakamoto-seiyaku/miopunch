//! Scheme E2 Dev Lens (Variant A*): Apple porcelain workstation cards with
//! anodized obsidian terminal stages, live `tmux` workspace sessions, native
//! terminal launcher, outbound port forwarding, and local Serve whitelist.

use miocube_types::{
    NodeId,
    host_ipc::{AclService, ForwardProtocol},
};
use nsh_base::input;
use nsh_core::{
    element::{AnyElement, dynamic, each, set_clipboard, when},
    prelude::*,
};

use crate::{
    Ui,
    devices_v3::DeviceDetailTab,
    node::{Action, Device, Snapshot, TerminalPeerWorkspaces},
    terminal_launch::{self, LaunchOutcome, TERMINAL_APP_OPTIONS},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button_sm, apple_tile, badge, empty_state,
        inline_note, lens_section_head, obsidian_stage, row_item, row_list,
    },
};

#[derive(Clone, PartialEq)]
struct DevHostItem {
    device: Device,
    connected: bool,
    terminal_allowed: bool,
    terminal_supported: bool,
    terminal_enabled: bool,
    workspaces: TerminalPeerWorkspaces,
    forward_count: usize,
    mesh_ip: Option<String>,
}

fn peer_display_name(device: &Device) -> String {
    device
        .display_name
        .clone()
        .unwrap_or_else(|| crate::short_id(&device.id).to_owned())
}

fn is_dev_terminal_candidate(snapshot: &Snapshot, device: &Device) -> Option<(bool, bool, bool)> {
    if device.own {
        return None;
    }
    let node_id: NodeId = device.id.parse().ok()?;
    let remote = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.remote_acl.as_ref());
    if let Some(remote) = remote
        && let Some(svc) = remote
            .services
            .iter()
            .find(|s| s.provider == node_id && s.service == AclService::Terminal)
    {
        if svc.supported == Some(false) {
            return None;
        }
        return Some((
            svc.supported.unwrap_or(true),
            svc.enabled.unwrap_or(true),
            svc.allowed,
        ));
    }
    // Before remote ACL finishes loading, still surface non-guest peers.
    Some((true, true, true))
}

pub(crate) fn render(ui: Ui, p: UiPalette) -> AnyElement {
    let hosts = computed(move || {
        ui.state.with(|snapshot| {
            let forwards = snapshot
                .host_features
                .as_ref()
                .and_then(|f| f.forward_rules.as_ref());
            let vn_peers = snapshot.virtual_network.as_ref().map(|v| &v.peers);
            snapshot
                .devices
                .iter()
                .filter_map(|device| {
                    let (supported, enabled, allowed) =
                        is_dev_terminal_candidate(snapshot, device)?;
                    let node_id: Option<NodeId> = device.id.parse().ok();
                    let forward_count = forwards
                        .zip(node_id)
                        .map(|(rules, id)| rules.iter().filter(|r| r.peer == id).count())
                        .unwrap_or(0);
                    let mesh_ip = vn_peers.and_then(|peers| {
                        peers
                            .iter()
                            .find(|peer| peer.peer.to_string() == device.id)
                            .and_then(|peer| peer.ipv4.clone())
                    });
                    let (_, connected, _) =
                        crate::devices_v3::device_connection(snapshot, device);
                    let workspaces = snapshot
                        .terminal_workspaces
                        .get(&device.id)
                        .cloned()
                        .unwrap_or_default();
                    Some(DevHostItem {
                        device: device.clone(),
                        connected,
                        terminal_allowed: allowed,
                        terminal_supported: supported,
                        terminal_enabled: enabled,
                        workspaces,
                        forward_count,
                        mesh_ip,
                    })
                })
                .collect::<Vec<_>>()
        })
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
    let dual_cols = computed(move || {
        if ui.devices_home.width.get() >= 860.0 {
            2u16
        } else {
            1u16
        }
    });
    let new_term_peer = signal(Option::<String>::None);
    let new_term_draft = signal(String::new());
    let term_picker_open = signal(false);

    // Inline form states for outbound port forward & local Serve whitelist.
    let fw_form_open = signal(false);
    let fw_peer = signal(String::new());
    let fw_local_port = signal(String::from("15432"));
    let fw_remote_target = signal(String::from("127.0.0.1:5432"));
    let fw_udp = signal(false);
    let fw_error = signal(Option::<String>::None);

    let serve_form_open = signal(false);
    let serve_label = signal(String::new());
    let serve_target = signal(String::from("127.0.0.1:3000"));
    let serve_error = signal(Option::<String>::None);

    let padding = move || px(if ui.devices_home.width.get() < 780.0 { 14.0 } else { 28.0 });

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
                .child(
                    // Header bar: Remote Terminal Workstations + Preferred Terminal selector
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(lens_section_head(
                            "远端终端",
                            Some("点击会话直接打开本地终端"),
                            p,
                        ))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(action_button_sm(
                                    "刷新会话",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        let list = hosts.get_untracked();
                                        for h in list {
                                            if h.connected && h.terminal_allowed {
                                                ui.send(Action::ListTerminalWorkspaces {
                                                    peer: h.device.id,
                                                });
                                            }
                                        }
                                    },
                                ))
                                .child(dynamic(move || {
                                    let current = ui.preferred_terminal.get();
                                    let label = format!(
                                        "终端：{}",
                                        terminal_launch::terminal_app_label(&current)
                                    );
                                    action_button_sm(
                                        label,
                                        ButtonVariant::Secondary,
                                        p,
                                        move || term_picker_open.update(|v| *v = !*v),
                                    )
                                })),
                        ),
                )
                .child(when(term_picker_open, move || {
                    let row = TERMINAL_APP_OPTIONS.into_iter().fold(
                        view().flex_row().flex_wrap().gap(px(6.0)),
                        |bar, (key, label)| {
                            let active = computed(move || ui.preferred_terminal.get() == key);
                            bar.child(dynamic(move || {
                                let variant = if active.get() {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                };
                                action_button_sm(label, variant, p, move || {
                                    ui.set_preferred_terminal(key.to_owned());
                                    term_picker_open.set(false);
                                })
                            }))
                        },
                    );
                    apple_tile(p)
                        .p(px(12.0))
                        .child(
                            text("选择点击会话时拉起的本地终端应用")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        )
                        .child(row)
                }))
                .child(when(
                    move || hosts.with(Vec::is_empty),
                    move || {
                        empty_state(
                            "暂无可连接终端的远端设备",
                            "当网络中有支持远端终端的成员设备在线时，会在这里显示其工作站卡片。",
                            p,
                        )
                    },
                ))
                .child(when(
                    move || hosts.with(|rows| !rows.is_empty()),
                    move || {
                        view().grid().grid_cols(columns).gap(px(14.0)).child(each(
                            hosts,
                            |item| item.device.id.clone(),
                            move |item, _| {
                                workstation_card(ui, item.get(), new_term_peer, new_term_draft, p)
                            },
                        ))
                    },
                ))
                // Dual-column Port Forwarding & Local Serve section
                .child(
                    view()
                        .grid()
                        .grid_cols(dual_cols)
                        .gap(px(16.0))
                        .child(forwards_panel(
                            ui,
                            forwards,
                            hosts,
                            fw_form_open,
                            fw_peer,
                            fw_local_port,
                            fw_remote_target,
                            fw_udp,
                            fw_error,
                            p,
                        ))
                        .child(serve_panel(
                            ui,
                            serve_rules,
                            serve_form_open,
                            serve_label,
                            serve_target,
                            serve_error,
                            p,
                        )),
                ),
        )
        .into_element()
}

fn workstation_card(
    ui: Ui,
    item: DevHostItem,
    new_term_peer: Signal<Option<String>>,
    new_term_draft: Signal<String>,
    p: UiPalette,
) -> AnyElement {
    let peer_id = item.device.id.clone();
    let name = peer_display_name(&item.device);
    let online = item.connected;
    let can_connect = online && item.terminal_allowed && item.terminal_supported && item.terminal_enabled;
    let led_color = if can_connect {
        p.terminal_ok
    } else if online {
        p.amber
    } else {
        p.dot_offline
    };
    let subtitle = if !online {
        "离线".to_owned()
    } else if !item.terminal_enabled {
        "远端终端未开启".to_owned()
    } else if !item.terminal_allowed {
        "未授权本机访问".to_owned()
    } else if item.workspaces.loading {
        "正在同步会话…".to_owned()
    } else if item.workspaces.workspaces.is_empty() {
        "就绪 · 可新建终端会话".to_owned()
    } else {
        format!("{} 个活跃会话", item.workspaces.workspaces.len())
    };

    let peer_for_new = peer_id.clone();
    let peer_for_new_check = peer_id.clone();
    let peer_for_refresh = peer_id.clone();
    let peer_for_detail = peer_id.clone();
    let peer_for_default = name.clone();
    let peer_for_submit = name.clone();

    let stage_sessions = {
        let mut stage = obsidian_stage(p).min_h(px(116.0)).justify_between().gap(px(10.0));
        // Top hardware bezel bar: LED + peer hostname + optional mesh IP
        let mut top = view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .child(view().size(px(8.0)).rounded_full().bg(led_color))
                    .child(
                        text(format!("ssh {}", name))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.terminal_text),
                    ),
            );
        if let Some(ip) = item.mesh_ip.clone() {
            let ip_copy = ip.clone();
            top = top.child(
                nsh_base::button()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(5.0))
                    .bg(p.terminal_header)
                    .border_1()
                    .border_color(p.terminal_border)
                    .on_press(move || {
                        set_clipboard(ip_copy.clone());
                        ui.show_toast(format!("已复制私网地址 {}", ip_copy));
                    })
                    .child(text(ip).text_size(px(10.5)).text_color(p.terminal_muted)),
            );
        }
        stage = stage.child(top);

        // Session keys row (live tmux workspaces or default shell launch key)
        if let Some(err) = item.workspaces.error.clone() {
            stage = stage.child(
                text(crate::sanitize_diagnostic_text(&err))
                    .text_size(px(11.0))
                    .text_color(p.amber),
            );
        } else if item.workspaces.workspaces.is_empty() {
            let launch_peer = peer_for_default.clone();
            stage = stage.child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(
                        nsh_base::button()
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(7.0))
                            .bg(p.terminal_header)
                            .border_1()
                            .border_color(p.terminal_border)
                            .disabled(!can_connect)
                            .on_press(move || launch_terminal_action(ui, &launch_peer, None))
                            .child(
                                text("打开默认终端 ›")
                                    .text_size(px(11.5))
                                    .text_color(p.terminal_prompt),
                            ),
                    ),
            );
        } else {
            let ws_row = item.workspaces.workspaces.iter().take(5).fold(
                view().flex_row().flex_wrap().gap(px(6.0)),
                |row, ws| {
                    let ws_open = ws.clone();
                    let ws_end = ws.clone();
                    let ws_label = ws.clone();
                    let peer_name = name.clone();
                    let peer_id_end = peer_id.clone();
                    row.child(
                        view()
                            .flex_row()
                            .items_center()
                            .rounded(px(7.0))
                            .bg(p.terminal_header)
                            .border_1()
                            .border_color(p.terminal_border)
                            .child(
                                nsh_base::button()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .disabled(!can_connect)
                                    .on_press(move || {
                                        launch_terminal_action(ui, &peer_name, Some(&ws_open))
                                    })
                                    .child(
                                        text(ws_label)
                                            .text_size(px(11.5))
                                            .text_color(p.terminal_text),
                                    ),
                            )
                            .child(
                                nsh_base::button()
                                    .px(px(6.0))
                                    .py(px(4.0))
                                    .disabled(!can_connect)
                                    .on_press(move || {
                                        ui.send(Action::EndTerminalWorkspace {
                                            peer: peer_id_end.clone(),
                                            workspace: ws_end.clone(),
                                        });
                                        ui.show_toast(format!("已请求结束会话 {}", ws_end));
                                    })
                                    .child(text("×").text_size(px(11.0)).text_color(p.terminal_muted)),
                            ),
                    )
                },
            );
            stage = stage.child(ws_row);
        }
        stage
    };

    apple_tile(p)
        .p(px(14.0))
        .gap(px(10.0))
        .child(stage_sessions)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w(px(0.0))
                        .child(
                            text(name)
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
                        .gap(px(5.0))
                        .child(
                            action_button_sm("+ 新终端", ButtonVariant::Secondary, p, move || {
                                if new_term_peer.get_untracked().as_deref()
                                    == Some(peer_for_new.as_str())
                                {
                                    new_term_peer.set(None);
                                } else {
                                    new_term_draft.set(String::new());
                                    new_term_peer.set(Some(peer_for_new.clone()));
                                }
                            })
                            .disabled(!can_connect),
                        )
                        .child(action_button_sm(
                            "刷新",
                            ButtonVariant::Ghost,
                            p,
                            move || {
                                ui.send(Action::ListTerminalWorkspaces {
                                    peer: peer_for_refresh.clone(),
                                });
                            },
                        ))
                        .child(action_button_sm(
                            "详情",
                            ButtonVariant::Ghost,
                            p,
                            move || ui.open_detail(peer_for_detail.clone(), DeviceDetailTab::Overview),
                        )),
                ),
        )
        .child(when(
            move || new_term_peer.get().as_deref() == Some(peer_for_new_check.as_str()),
            move || {
                let target_name = peer_for_submit.clone();
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .pt(px(4.0))
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        input()
                            .flex_1()
                            .value(new_term_draft)
                            .on_change(move |v: &str| new_term_draft.set(v.to_owned()))
                            .placeholder("会话名（留空直接进入默认终端）"),
                    )
                    .child(action_button_sm(
                        "打开",
                        ButtonVariant::Primary,
                        p,
                        move || {
                            let ws = new_term_draft.get_untracked();
                            let ws_opt = (!ws.trim().is_empty()).then_some(ws.trim().to_owned());
                            launch_terminal_action(ui, &target_name, ws_opt.as_deref());
                            new_term_peer.set(None);
                        },
                    ))
            },
        ))
        .into_element()
}

fn launch_terminal_action(ui: Ui, peer: &str, workspace: Option<&str>) {
    let preferred = ui.preferred_terminal.get_untracked();
    match terminal_launch::launch_or_copy(peer, workspace, &preferred) {
        LaunchOutcome::Launched(cmd) => ui.show_toast(format!("已打开终端：{cmd}")),
        LaunchOutcome::Copied(cmd) => ui.show_toast(format!("已复制终端命令：{cmd}")),
        LaunchOutcome::Failed(msg) => ui.show_toast(msg),
    }
}

#[allow(clippy::too_many_arguments)]
fn forwards_panel(
    ui: Ui,
    forwards: Memo<Vec<miocube_types::host_ipc::ForwardRuleSummary>>,
    hosts: Memo<Vec<DevHostItem>>,
    form_open: Signal<bool>,
    fw_peer: Signal<String>,
    fw_local_port: Signal<String>,
    fw_remote_target: Signal<String>,
    fw_udp: Signal<bool>,
    fw_error: Signal<Option<String>>,
    p: UiPalette,
) -> View {
    let header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .child(lens_section_head(
            "端口转发",
            Some("把远端端口映射到本机"),
            p,
        ))
        .child(action_button_sm(
            "+ 添加转发",
            ButtonVariant::Secondary,
            p,
            move || {
                if fw_peer.get_untracked().is_empty()
                    && let Some(first) = hosts.get_untracked().first()
                {
                    fw_peer.set(first.device.id.clone());
                }
                fw_error.set(None);
                form_open.update(|v| *v = !*v);
            },
        ));

    let list = row_list(p)
        .child(when(
            move || forwards.with(Vec::is_empty),
            move || {
                row_item(p, false).child(
                    text("尚未创建端口转发。可将远端数据库或开发服务映射到本机端口。")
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
                let id = rule.id.clone();
                let peer_label = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &rule.peer.to_string()));
                let proto = rule.protocol.as_str().to_uppercase();
                let bind = rule.bind_addr.to_string();
                let target = rule.target.to_string();
                row_item(p, false)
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
                                    .gap(px(6.0))
                                    .child(badge(proto, Tone::Blue, p))
                                    .child(
                                        text(format!("{bind} → {peer_label} ({target})"))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1),
                                    ),
                            )
                            .child(
                                text("本地监听已绑定（到达能力取决于对端服务和授权）")
                                    .text_size(px(11.0))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child(action_button_sm(
                        "停止",
                        ButtonVariant::Danger,
                        p,
                        move || {
                            ui.send(Action::StopForward { id: id.clone() });
                        },
                    ))
            },
        ));

    let form = when(form_open, move || {
        let peer_picker = dynamic(move || {
            let items = hosts.get();
            items.into_iter().fold(
                view().flex_row().flex_wrap().gap(px(5.0)),
                |row, item| {
                    let id = item.device.id.clone();
                    let id_check = id.clone();
                    let label = peer_display_name(&item.device);
                    let selected = computed(move || fw_peer.get() == id_check);
                    row.child(dynamic(move || {
                        let variant = if selected.get() {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        };
                        let id_set = id.clone();
                        action_button_sm(label.clone(), variant, p, move || {
                            fw_peer.set(id_set.clone())
                        })
                    }))
                },
            )
        });
        apple_tile(p)
            .p(px(14.0))
            .gap(px(10.0))
            .child(
                text("目标设备")
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_2),
            )
            .child(peer_picker)
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(4.0))
                            .flex_1()
                            .child(text("本机端口").text_size(px(11.5)).text_color(p.text_2))
                            .child(
                                input()
                                    .value(fw_local_port)
                                    .on_change(move |v: &str| fw_local_port.set(v.to_owned()))
                                    .placeholder("15432"),
                            ),
                    )
                    .child(
                        view()
                            .flex_col()
                            .gap(px(4.0))
                            .flex_1()
                            .child(text("远端目标地址").text_size(px(11.5)).text_color(p.text_2))
                            .child(
                                input()
                                    .value(fw_remote_target)
                                    .on_change(move |v: &str| fw_remote_target.set(v.to_owned()))
                                    .placeholder("127.0.0.1:5432"),
                            ),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(dynamic(move || {
                        let udp = fw_udp.get();
                        view()
                            .flex_row()
                            .gap(px(6.0))
                            .child(action_button_sm(
                                "TCP",
                                if !udp {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || fw_udp.set(false),
                            ))
                            .child(action_button_sm(
                                "UDP",
                                if udp {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || fw_udp.set(true),
                            ))
                    }))
                    .child(
                        view()
                            .flex_row()
                            .gap(px(6.0))
                            .child(action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                                form_open.set(false)
                            }))
                            .child(action_button_sm(
                                "启动转发",
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    let peer_raw = fw_peer.get_untracked();
                                    let Ok(peer) = peer_raw.parse::<NodeId>() else {
                                        fw_error.set(Some("请先选择一台有效的目标设备。".into()));
                                        return;
                                    };
                                    let port_str = fw_local_port.get_untracked();
                                    let Ok(port) = port_str.trim().parse::<u16>() else {
                                        fw_error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
                                        return;
                                    };
                                    if port == 0 {
                                        fw_error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
                                        return;
                                    }
                                    let target = fw_remote_target.get_untracked().trim().to_owned();
                                    if target.parse::<std::net::SocketAddr>().is_err() {
                                        fw_error.set(Some("远端目标需为 IP:端口（如 127.0.0.1:5432）。".into()));
                                        return;
                                    }
                                    let protocol = if fw_udp.get_untracked() {
                                        ForwardProtocol::Udp
                                    } else {
                                        ForwardProtocol::Tcp
                                    };
                                    ui.send(Action::StartForward {
                                        peer,
                                        bind_addr: format!("127.0.0.1:{port}"),
                                        target,
                                        protocol,
                                    });
                                    fw_error.set(None);
                                    form_open.set(false);
                                },
                            )),
                    ),
            )
            .child(dynamic(move || {
                fw_error.get().map(|err| inline_note(err, Tone::Red, p))
            }))
    });

    view().flex_col().gap(px(10.0)).child(header).child(form).child(list)
}

fn serve_panel(
    ui: Ui,
    serve_rules: Memo<Vec<miocube_types::host_ipc::ServeRuleSummary>>,
    form_open: Signal<bool>,
    serve_label: Signal<String>,
    serve_target: Signal<String>,
    serve_error: Signal<Option<String>>,
    p: UiPalette,
) -> View {
    let header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .child(lens_section_head(
            "本机公开服务",
            Some("仅白名单设备可访问"),
            p,
        ))
        .child(action_button_sm(
            "+ 暴露端口",
            ButtonVariant::Secondary,
            p,
            move || {
                serve_error.set(None);
                form_open.update(|v| *v = !*v);
            },
        ));

    let list = row_list(p)
        .child(when(
            move || serve_rules.with(Vec::is_empty),
            move || {
                row_item(p, false).child(
                    text("尚未在本机暴露服务端口。添加后可在设备详情或设置中按设备调整白名单。")
                        .text_size(px(12.5))
                        .text_color(p.text_3),
                )
            },
        ))
        .child(each(
            serve_rules,
            |r| r.id.clone(),
            move |rule, idx| {
                let rule = rule.get();
                let id_toggle = rule.id.clone();
                let id_rm = rule.id.clone();
                let enabled = rule.enabled;
                let title = if rule.name.trim().is_empty() {
                    rule.target.to_string()
                } else {
                    format!("{} ({})", rule.name, rule.target)
                };
                let peers_hint = format!("{} 台已授权", rule.allowed_peers.len());
                row_item(p, false)
                    .border_t(move || px(if idx.get() == 0 { 0.0 } else { 1.0 }))
                    .border_color(p.border)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text(title)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(text(peers_hint).text_size(px(11.0)).text_color(p.text_3)),
                    )
                    .child(
                        view()
                            .flex_row()
                            .gap(px(5.0))
                            .child(action_button_sm(
                                if enabled { "已启用" } else { "已暂停" },
                                if enabled {
                                    ButtonVariant::Secondary
                                } else {
                                    ButtonVariant::Ghost
                                },
                                p,
                                move || {
                                    ui.send(Action::SetServeRuleEnabled {
                                        id: id_toggle.clone(),
                                        enabled: !enabled,
                                    });
                                },
                            ))
                            .child(action_button_sm("移除", ButtonVariant::Danger, p, move || {
                                ui.send(Action::RemoveServeRule { id: id_rm.clone() });
                            })),
                    )
            },
        ));

    let form = when(form_open, move || {
        apple_tile(p)
            .p(px(14.0))
            .gap(px(10.0))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(4.0))
                            .flex_1()
                            .child(text("服务名称").text_size(px(11.5)).text_color(p.text_2))
                            .child(
                                input()
                                    .value(serve_label)
                                    .on_change(move |v: &str| serve_label.set(v.to_owned()))
                                    .placeholder("如 Dev API"),
                            ),
                    )
                    .child(
                        view()
                            .flex_col()
                            .gap(px(4.0))
                            .flex_1()
                            .child(text("本机目标地址").text_size(px(11.5)).text_color(p.text_2))
                            .child(
                                input()
                                    .value(serve_target)
                                    .on_change(move |v: &str| serve_target.set(v.to_owned()))
                                    .placeholder("127.0.0.1:3000"),
                            ),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .justify_end()
                    .gap(px(6.0))
                    .child(action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                        form_open.set(false)
                    }))
                    .child(action_button_sm(
                        "保存并授权全部成员",
                        ButtonVariant::Primary,
                        p,
                        move || {
                            let target = serve_target.get_untracked().trim().to_owned();
                            if target.parse::<std::net::SocketAddr>().is_err() {
                                serve_error
                                    .set(Some("本机目标地址需为 IP:端口（如 127.0.0.1:3000）。".into()));
                                return;
                            }
                            let peers: Vec<NodeId> = ui.state.with_untracked(|s| {
                                s.devices
                                    .iter()
                                    .filter(|d| !d.own)
                                    .filter_map(|d| d.id.parse().ok())
                                    .collect()
                            });
                            if peers.is_empty() {
                                serve_error.set(Some("当前网络中暂无其他成员可授权。".into()));
                                return;
                            }
                            let label_raw = serve_label.get_untracked().trim().to_owned();
                            ui.send(Action::AddServeRule {
                                target,
                                label: (!label_raw.is_empty()).then_some(label_raw),
                                allowed_peers: peers,
                            });
                            serve_error.set(None);
                            form_open.set(false);
                        },
                    )),
            )
            .child(dynamic(move || {
                serve_error.get().map(|err| inline_note(err, Tone::Red, p))
            }))
    });

    view().flex_col().gap(px(10.0)).child(header).child(form).child(list)
}

#[allow(dead_code)]
fn _icon_anchor(p: UiPalette) -> AnyElement {
    icon_view(UiIcon::Server, 16.0, p.text_2).into_element()
}

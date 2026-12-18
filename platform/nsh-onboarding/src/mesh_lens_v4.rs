//! Scheme E2 Mesh Lens (Variant B): 1 obsidian local beacon + cold titanium
//! peer nameplate gallery, side-by-side LAN subnet routes (4via6), and
//! collapsible access rules — zero internal layer numbers ("L1"/"L3"/"第3.5层").

use std::rc::Rc;

use miocube_types::virtual_network::{PeerVirtualIpDto, SubnetAcceptMode, SubnetRouteViewDto};
use nsh_core::{
    element::{AnyElement, dynamic, each, set_clipboard, when},
    prelude::*,
};

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
use crate::Route;
use crate::{
    Ui,
    network_v3::NetworkTab,
    node::Action,
    terminal_launch::{self, LaunchOutcome},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button_sm, apple_tile, badge, empty_state,
        inline_note, lens_section_head, obsidian_stage, row_item, row_list,
    },
};

pub(crate) fn render(ui: Ui, p: UiPalette) -> AnyElement {
    let vn = computed(move || ui.state.with(|s| s.virtual_network.clone()));
    let vn_stale = computed(move || ui.state.with(|s| s.virtual_network_stale));
    let columns = computed(move || {
        let w = ui.devices_home.width.get();
        if w >= 1040.0 {
            3u16
        } else if w >= 680.0 {
            2u16
        } else {
            1u16
        }
    });
    let padding = move || px(if ui.devices_home.width.get() < 780.0 { 14.0 } else { 28.0 });
    let rules_open = signal(false);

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
                .child(dynamic(move || {
                    let Some(status) = vn.get() else {
                        return view()
                            .flex_col()
                            .gap(px(14.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(lens_section_head(
                                        "私网设备",
                                        Some("正在同步虚拟私网状态"),
                                        p,
                                    ))
                                    .child(action_button_sm(
                                        "刷新私网状态",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || ui.send(Action::RefreshVirtualNetwork),
                                    )),
                            )
                            .child(empty_state(
                                "私网状态尚未就绪",
                                "正在同步虚拟私网配置，或当前节点暂未加载私网模块。",
                                p,
                            ))
                            .into_element();
                    };

                    let pool_cidr = status.pool.ipv4_cidr.clone();
                    let enabled = status.enabled;
                    let running = status.running;
                    let local_v4 = status
                        .local_ipv4
                        .clone()
                        .unwrap_or_else(|| "待分配".to_owned());
                    let local_v6 = status.local_ipv6.clone();
                    let local_name = ui.state.with_untracked(|s| {
                        s.display_name
                            .clone()
                            .or_else(|| {
                                s.devices
                                    .iter()
                                    .find(|d| d.own)
                                    .and_then(|d| d.display_name.clone())
                            })
                            .unwrap_or_else(|| "本机".to_owned())
                    });
                    let peers = status.peers.clone();
                    let routes = status.routes.clone();
                    let warnings = status.pool_overlay_warnings.clone();
                    let unsupported = (!status.supported).then(|| {
                        status
                            .unsupported_reason
                            .clone()
                            .unwrap_or_else(|| "当前平台暂不支持虚拟网卡私网。".to_owned())
                    });

                    let mut root = view().flex_col().gap(px(20.0));

                    if let Some(reason) = unsupported {
                        root = root.child(inline_note(reason, Tone::Amber, p));
                    }
                    if vn_stale.get() {
                        root = root.child(inline_note(
                            "私网视图正在后台同步，数据稍后自动刷新。",
                            Tone::Neutral,
                            p,
                        ));
                    }
                    for w in warnings {
                        root = root.child(inline_note(
                            format!("网段重叠提醒：{w}"),
                            Tone::Amber,
                            p,
                        ));
                    }

                    // Seg 1: 私网设备 (1 Obsidian Local Beacon + Cold Titanium Peer Nameplates)
                    root = root.child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(lens_section_head(
                                "私网设备",
                                Some(if running { "点地址即复制" } else { "已暂停" }),
                                p,
                            ))
                            .child(
                                view()
                                    .flex_row()
                                    .gap(px(6.0))
                                    .child(action_button_sm(
                                        "刷新",
                                        ButtonVariant::Ghost,
                                        p,
                                        move || ui.send(Action::RefreshVirtualNetwork),
                                    ))
                                    .child(action_button_sm(
                                        "完整私网管理 ›",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || ui.open_network(NetworkTab::VirtualNetwork),
                                    )),
                            ),
                    );

                    // Build 3-col gallery: first slot is Obsidian Local Beacon, followed by peer cards
                    let mut grid = view().grid().grid_cols(columns).gap(px(14.0));
                    grid = grid.child(local_beacon_card(
                        ui,
                        local_name,
                        local_v4,
                        local_v6,
                        pool_cidr,
                        enabled,
                        running,
                        status.can_manage_local,
                        p,
                    ));
                    for peer in peers {
                        grid = grid.child(peer_nameplate_card(ui, peer, p));
                    }
                    root = root.child(grid);

                    // Seg 2: 跨局域网子网（LAN 子网与 4via6）
                    root = root.child(
                        view()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(lens_section_head(
                                        "局域网路由",
                                        Some("访问远端家庭或办公室局域网"),
                                        p,
                                    ))
                                    .child(action_button_sm(
                                        "发布本机局域网 ›",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || ui.open_network(NetworkTab::VirtualNetwork),
                                    )),
                            )
                            .child(if routes.is_empty() {
                                row_list(p)
                                    .child(row_item(p, false).child(
                                        text("当前没有已发布的局域网路由。可在完整私网管理中将本机物理局域网分享给其他成员。")
                                            .text_size(px(12.5))
                                            .text_color(p.text_3),
                                    ))
                                    .into_element()
                            } else {
                                let routes_sig = signal(routes);
                                view()
                                    .grid()
                                    .grid_cols(computed(move || {
                                        if ui.devices_home.width.get() >= 840.0 {
                                            2u16
                                        } else {
                                            1u16
                                        }
                                    }))
                                    .gap(px(12.0))
                                    .child(each(
                                        routes_sig,
                                        |r| r.route_id.clone(),
                                        move |route, _| subnet_site_card(ui, route.get(), p),
                                    ))
                                    .into_element()
                            }),
                    );

                    // Seg 3: Collapsible Access Rules entry
                    root = root.child(
                        apple_tile(p)
                            .p(px(14.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        view()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                text("私网访问规则")
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_1),
                                            )
                                            .child(
                                                text("默认拒绝未授权入站流量；可按设备精细放行端口与局域网。")
                                                    .text_size(px(12.0))
                                                    .text_color(p.text_3),
                                            ),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .gap(px(6.0))
                                            .child(action_button_sm(
                                                if rules_open.get() { "收起" } else { "展开摘要" },
                                                ButtonVariant::Ghost,
                                                p,
                                                move || rules_open.update(|v| *v = !*v),
                                            ))
                                            .child(action_button_sm(
                                                "编辑规则 ›",
                                                ButtonVariant::Secondary,
                                                p,
                                                move || ui.open_network(NetworkTab::VirtualNetwork),
                                            )),
                                    ),
                            )
                            .child(when(rules_open, move || {
                                view()
                                    .pt(px(8.0))
                                    .border_t_1()
                                    .border_color(p.border)
                                    .child(
                                        text("提示：所有私网入站与局域网转发规则均需通过签名生效，点击「编辑规则 ›」可逐条配置 TCP/UDP 端口及放行成员。")
                                            .text_size(px(12.0))
                                            .text_color(p.text_2),
                                    )
                            })),
                    );

                    root.into_element()
                })),
        )
        .into_element()
}

#[allow(clippy::too_many_arguments)]
fn local_beacon_card(
    ui: Ui,
    local_name: String,
    local_v4: String,
    local_v6: Option<String>,
    pool_cidr: String,
    enabled: bool,
    running: bool,
    can_manage: bool,
    p: UiPalette,
) -> AnyElement {
    let v4_copy = local_v4.clone();
    let mut stage = obsidian_stage(p)
        .p(px(16.0))
        .gap(px(10.0))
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
                        .gap(px(7.0))
                        .child(
                            view()
                                .size(px(8.0))
                                .rounded_full()
                                .bg(if running { p.terminal_ok } else { p.amber }),
                        )
                        .child(
                            text(format!("{} · 本机", local_name))
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.terminal_text),
                        ),
                )
                .child(
                    action_button_sm(
                        if enabled { "已开启" } else { "已关闭" },
                        if enabled {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        },
                        p,
                        move || ui.send(Action::SetVirtualNetworkEnabled(!enabled)),
                    )
                    .disabled(!can_manage),
                ),
        )
        .child(
            nsh_base::button()
                .self_start()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(7.0))
                .bg(p.terminal_header)
                .border_1()
                .border_color(p.terminal_border)
                .on_press(move || {
                    set_clipboard(v4_copy.clone());
                    ui.show_toast(format!("已复制本机私网地址 {}", v4_copy));
                })
                .child(
                    text(local_v4)
                        .text_size(px(18.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.terminal_text),
                ),
        );

    if let Some(v6) = local_v6 {
        let v6_copy = v6.clone();
        stage = stage.child(
            nsh_base::button()
                .self_start()
                .on_press(move || {
                    set_clipboard(v6_copy.clone());
                    ui.show_toast(format!("已复制 IPv6 地址 {}", v6_copy));
                })
                .child(text(v6).text_size(px(10.5)).text_color(p.terminal_muted)),
        );
    }

    stage
        .child(
            view()
                .pt(px(6.0))
                .border_t_1()
                .border_color(p.terminal_border)
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(format!("私网网段 {pool_cidr}"))
                        .text_size(px(11.5))
                        .text_color(p.terminal_muted),
                )
                .child(
                    nsh_base::button()
                        .on_press(move || ui.open_network(NetworkTab::VirtualNetwork))
                        .child(
                            text("配置 ›")
                                .text_size(px(11.5))
                                .text_color(p.terminal_prompt),
                        ),
                ),
        )
        .into_element()
}

fn peer_nameplate_card(ui: Ui, peer: PeerVirtualIpDto, p: UiPalette) -> AnyElement {
    let ip_v4 = peer.ipv4.clone().unwrap_or_else(|| "未分配".to_owned());
    let ip_copy = ip_v4.clone();
    let alias = if peer.alias.trim().is_empty() {
        crate::short_id(&peer.peer.to_string()).to_owned()
    } else {
        peer.alias.clone()
    };
    let alias_ssh = alias.clone();
    let online = peer.online;
    let peer_id_str = peer.peer.to_string();

    let mut card_v = apple_tile(p)
        .p(px(15.0))
        .gap(px(10.0))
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
                        .gap(px(7.0))
                        .child(
                            view()
                                .size(px(8.0))
                                .rounded_full()
                                .bg(if online { p.green } else { p.dot_offline }),
                        )
                        .child(
                            text(alias)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        ),
                )
                .child(badge(
                    if peer.conflict_unresolved {
                        "地址冲突"
                    } else if online {
                        "已连通"
                    } else {
                        "离线"
                    },
                    if peer.conflict_unresolved {
                        Tone::Amber
                    } else if online {
                        Tone::Green
                    } else {
                        Tone::Neutral
                    },
                    p,
                )),
        )
        .child(
            nsh_base::button()
                .self_start()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(7.0))
                .bg(p.bg_subtle)
                .border_1()
                .border_color(p.border)
                .on_press(move || {
                    set_clipboard(ip_copy.clone());
                    ui.show_toast(format!("已复制私网地址 {}", ip_copy));
                })
                .child(
                    text(ip_v4)
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                ),
        );

    if let Some(v6) = peer.ipv6 {
        let v6_copy = v6.clone();
        card_v = card_v.child(
            nsh_base::button()
                .self_start()
                .on_press(move || {
                    set_clipboard(v6_copy.clone());
                    ui.show_toast(format!("已复制 IPv6 地址 {}", v6_copy));
                })
                .child(text(v6).text_size(px(10.5)).text_color(p.text_3)),
        );
    }

    card_v
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    action_button_sm("SSH", ButtonVariant::Secondary, p, move || {
                        let pref = ui.preferred_terminal.get_untracked();
                        match terminal_launch::launch_or_copy(&alias_ssh, None, &pref) {
                            LaunchOutcome::Launched(c) => ui.show_toast(format!("已打开终端：{c}")),
                            LaunchOutcome::Copied(c) => ui.show_toast(format!("已复制命令：{c}")),
                            LaunchOutcome::Failed(m) => ui.show_toast(m),
                        }
                    })
                    .disabled(!online),
                )
                .child(action_button_sm("测速与链路", ButtonVariant::Ghost, p, move || {
                    let _ = &peer_id_str;
                    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
                    ui.navigate(Route::Links);
                })),
        )
        .into_element()
}

fn subnet_site_card(ui: Ui, route: SubnetRouteViewDto, p: UiPalette) -> AnyElement {
    let title = route
        .label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("站点 #{}", route.site_id));
    let accepted = route.local_accepted;
    let route_id = route.route_id.clone();
    let via6 = route.via6_prefix.clone();
    let via6_copy = via6.clone();
    let mode = route.accept_mode.unwrap_or(SubnetAcceptMode::Via6);

    apple_tile(p)
        .p(px(14.0))
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            text(title)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(format!("目标网段 {}", route.prefix))
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                )
                .child(badge(
                    if route.installed {
                        "已接通"
                    } else if accepted {
                        "待生效"
                    } else {
                        "未接入"
                    },
                    if route.installed {
                        Tone::Green
                    } else if accepted {
                        Tone::Amber
                    } else {
                        Tone::Neutral
                    },
                    p,
                )),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    action_button_sm(
                        if accepted { "取消接入" } else { "接入此局域网" },
                        if accepted {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Primary
                        },
                        p,
                        move || {
                            if accepted {
                                ui.send(Action::UnacceptSubnetRoute {
                                    route_id: route_id.clone(),
                                });
                            } else {
                                ui.send(Action::AcceptSubnetRoute {
                                    route_id: route_id.clone(),
                                    mode,
                                    preferred_provider: None,
                                });
                            }
                        },
                    ),
                )
                .child(accepted.then(move || {
                    action_button_sm("复制 4via6 前缀", ButtonVariant::Ghost, p, move || {
                        set_clipboard(via6_copy.clone());
                        ui.show_toast(format!("已复制 4via6 前缀 {}", via6_copy));
                    })
                })),
        )
        .into_element()
}

#[allow(dead_code)]
fn _keep_rc(_: Rc<()>) {}

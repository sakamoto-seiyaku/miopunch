//! Host-backed service policy, Serve allowlists and local forward listeners.

use std::{collections::BTreeSet, rc::Rc};

use miocube_types::NodeId;
use nsh_base::{SwitchElement, input, switch};
use nsh_core::{element, prelude::*};

use crate::{
    devices_v3::{device_name, host_ready, labeled_icon_button, network_available, node_id_text},
    node::{
        AclService, AclServiceSummary, Action, ForwardProtocol, ForwardRuleSummary,
        HostFeaturesSnapshot, LocalAclSnapshot, RemoteAclServiceSummary, RemoteAclSnapshot,
        ServeRuleProtocol, ServeRuleSummary, Snapshot,
    },
    ui_icons::*,
    ui_kit::*,
};

pub fn local_services_view(
    state: Signal<Snapshot>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> AnyElement {
    let local = computed(move || state.with(|snapshot| local_acl(snapshot).cloned()));
    let services = computed(move || {
        local.with(|acl| {
            acl.as_ref()
                .map_or_else(Vec::new, |acl| acl.services.clone())
        })
    });
    let peers = computed(move || state.with(member_peers));
    let live = computed(move || state.with(host_ready));
    let serve_rules = computed(move || {
        state.with(|snapshot| features(snapshot).map(|features| features.serve_rules.clone()))
    });
    let has_serve_inventory = computed(move || serve_rules.with(Option::is_some));
    let serve_dispatch = dispatch.clone();

    view()
        .flex_col()
        .gap(px(18.0))
        .child(
            view()
                .flex_col()
                .gap(px(10.0))
                .child(section_header("本机服务与白名单", None, p))
                .child(inline_note(
                    "默认拒绝未列入白名单的设备。关闭服务会保留白名单；重新开启后，只有已授权设备可以访问。",
                    Tone::Neutral,
                    p,
                ))
                .child(when(move || local.with(Option::is_none), move || {
                    empty_state("本机权限状态不可用", "等待宿主报告本机服务和白名单。", p)
                }))
                .child(each(services, |row| row.service.as_str(), move |row, _| {
                    local_service_row(row, peers, live, dispatch.clone(), p)
                })),
        )
        .child(
            when(has_serve_inventory, move || {
                serve_panel(serve_rules, peers, live, serve_dispatch.clone(), p)
            })
            .otherwise(move || {
                empty_state("对外服务白名单不可用", "等待宿主报告已配置的规则。", p)
            }),
        )
        .into_element()
}

pub fn forwarding_view(
    state: Signal<Snapshot>,
    peer: NodeId,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> AnyElement {
    let inventory = computed(move || {
        state.with(|snapshot| {
            features(snapshot)
                .and_then(|features| features.forward_rules.as_ref())
                .map(|rules| {
                    rules
                        .iter()
                        .filter(|rule| rule.peer == peer)
                        .cloned()
                        .collect::<Vec<_>>()
                })
        })
    });
    let rules = computed(move || inventory.get().unwrap_or_default());
    let has_inventory = computed(move || inventory.with(Option::is_some));
    let live = computed(move || state.with(host_ready));
    let available = computed(move || {
        state.with(|snapshot| network_available(snapshot) && has_remote_member(snapshot, peer))
    });
    let form_open = signal(false);
    let list_dispatch = dispatch.clone();

    view()
        .flex_col()
        .gap(px(14.0))
        .child(section_header("本机端口转发", None, p))
        .child(inline_note(
            "监听中只表示本机端口已绑定。对端是否放行、目标是否可达，要以实际连接为准。当前宿主未报告对端开放的服务清单。",
            Tone::Neutral,
            p,
        ))
        .child(
            when(has_inventory, move || {
                let dispatch = dispatch.clone();
                view()
                    .flex_col()
                    .gap(px(10.0))
                    .child(when(move || rules.with(Vec::is_empty), move || {
                        empty_state("暂无端口转发", "此设备没有正在监听的本机转发。", p)
                    }))
                    .child(each(rules, |rule| rule.id.clone(), {
                        let list_dispatch = list_dispatch.clone();
                        move |rule, _| forward_rule_row(rule, live, list_dispatch.clone(), p)
                    }))
                    .child(
                        when(form_open, move || forwarding_form(state, peer, available, form_open, dispatch.clone(), p))
                        .otherwise(move || {
                            action_button("添加端口转发", ButtonVariant::Primary, true, move || form_open.set(true), p)
                                .disabled(move || !available.get())
                                .self_start()
                        }),
                    )
            })
            .otherwise(move || {
                empty_state("端口转发不可用", "当前宿主尚未报告可管理的本机监听列表。", p)
            }),
        )
        .into_element()
}

pub fn remote_acl_view(
    state: Signal<Snapshot>,
    peer: NodeId,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> AnyElement {
    let acl = computed(move || state.with(|snapshot| remote_acl(snapshot).cloned()));
    let services = computed(move || {
        acl.with(|acl| {
            acl.as_ref().map_or_else(Vec::new, |acl| {
                acl.services
                    .iter()
                    .filter(|row| row.provider == peer)
                    .cloned()
                    .collect()
            })
        })
    });
    let live = computed(move || {
        state.with(|snapshot| host_ready(snapshot) && has_remote_member(snapshot, peer))
    });
    let can_edit = computed(move || live.get() && state.with(|snapshot| snapshot.administrator));
    let edit_dispatch = dispatch.clone();

    view()
        .flex_col()
        .gap(px(10.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .justify_between()
                .items_center()
                .gap(px(8.0))
                .child(section_header("对端服务权限", None, p))
                .child(action_button("刷新权限", ButtonVariant::Secondary, true, move || {
                    dispatch(Action::QueryRemoteProviderPolicies)
                }, p).disabled(move || !live.get())),
        )
        .child(inline_note(
            "这里显示本机账本观察到的能力、开关和授权。已在本机保存的版本不代表对端已经应用，也不代表链路可达。",
            Tone::Neutral,
            p,
        ))
        .child(when(move || services.with(Vec::is_empty), move || {
            dynamic(move || {
                if acl.with(Option::is_none) {
                    empty_state("对端权限状态不可用", "刷新以读取本机已保存的权限记录。", p)
                } else {
                    empty_state("暂无此设备的服务记录", "本机尚未观察到此设备的服务能力或权限。", p)
                }
            })
        }))
        .child(each(services, |row| row.service.as_str(), move |row, _| {
            remote_service_row(row, can_edit, edit_dispatch.clone(), p)
        }))
        .child(inline_note(
            "可用服务由提供端宿主决定。只有本网络管理员可修改远端设备对本机的授权；授权不会开启对端服务。",
            Tone::Neutral,
            p,
        ))
        .into_element()
}

fn features(snapshot: &Snapshot) -> Option<&HostFeaturesSnapshot> {
    snapshot.host_features.as_ref()
}

fn local_acl(snapshot: &Snapshot) -> Option<&LocalAclSnapshot> {
    features(snapshot)?.local_acl.as_ref()
}

fn remote_acl(snapshot: &Snapshot) -> Option<&RemoteAclSnapshot> {
    features(snapshot)?.remote_acl.as_ref()
}

fn has_remote_member(snapshot: &Snapshot, peer: NodeId) -> bool {
    snapshot
        .devices
        .iter()
        .any(|device| !device.own && device.id.parse().ok() == Some(peer))
}

pub(super) fn service_name(service: AclService) -> &'static str {
    match service {
        AclService::DesktopStream => "桌面串流",
        AclService::DesktopInput => "跨屏键鼠",
        AclService::Files => "文件接收",
        AclService::Clipboard => "通用剪贴板",
        AclService::Terminal => "远程命令行",
        AclService::TcpForward => "TCP 端口转发",
        AclService::UdpForward => "UDP 端口转发",
        AclService::Web => "内网网页代理",
    }
}

fn local_service_name(service: AclService) -> &'static str {
    match service {
        AclService::DesktopStream => "被看桌面（桌面串流）",
        AclService::DesktopInput => "跨屏键鼠接力",
        AclService::Clipboard => "剪贴板同步",
        _ => service_name(service),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PeerChoice {
    id: NodeId,
    name: String,
}

fn member_peers(snapshot: &Snapshot) -> Vec<PeerChoice> {
    snapshot
        .devices
        .iter()
        .filter(|device| !device.own)
        .filter_map(|device| {
            Some(PeerChoice {
                id: device.id.parse().ok()?,
                name: device_name(device),
            })
        })
        .collect()
}

fn service_switch(
    label: impl IntoReactive<Option<SharedString>>,
    checked: impl IntoReactive<bool>,
    disabled: impl IntoReactive<bool>,
    change: impl Fn(bool) + 'static,
    p: UiPalette,
) -> SwitchElement {
    // The host snapshot is the source of truth, including after failed writes.
    switch()
        .accessibility_label(label.into_reactive())
        .checked(checked.into_reactive())
        .disabled(disabled.into_reactive())
        .flex_shrink_0()
        .track_style(move |style| {
            style
                .w(px(36.0))
                .h(px(20.0))
                .p(px(2.0))
                .rounded_full()
                .bg(p.dot_offline)
                .checked(|style| style.bg(p.accent))
        })
        .thumb_style(move |style| {
            style
                .size(px(16.0))
                .rounded_full()
                .bg(p.bg_card)
                .checked(|style| style.translate_x(px(16.0)))
        })
        .disabled_style(|style| style.opacity(0.45))
        .focus_visible(move |style| style.outline(px(2.0)).outline_color(p.accent))
        .on_change(move |enabled: &bool| change(*enabled))
}

fn local_service_row(
    row: ReadSignal<AclServiceSummary>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let service = row.with_untracked(|row| row.service);
    let name = local_service_name(service);
    let expanded = signal(false);
    let can_edit = computed(move || live.get() && row.with(|row| row.supported));
    // The host can report Web capability without a configured provider. Its
    // generic service RPC can stop Web, but starting it requires host setup.
    let web_needs_setup =
        computed(move || service == AclService::Web && !row.with(|row| row.enabled));
    let summary = computed(move || {
        row.with(|row| {
            let grants = row.peer_rules.values().filter(|&&allowed| allowed).count();
            (row.supported, row.enabled, grants)
        })
    });
    let master_dispatch = dispatch.clone();

    card(p)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_col()
                        .gap(px(5.0))
                        .child(section_header(name, None, p))
                        .child(dynamic(move || {
                            let (supported, enabled, grants) = summary.get();
                            let (status, tone) = if !supported {
                                ("此宿主不支持", Tone::Neutral)
                            } else if enabled {
                                ("已开启", Tone::Green)
                            } else {
                                ("已关闭", Tone::Neutral)
                            };
                            let rule = if grants == 0 {
                                "默认拒绝".to_owned()
                            } else {
                                format!("{grants} 台已授权")
                            };
                            view()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.0))
                                .child(badge(status, tone, p))
                                .child(badge(rule, Tone::Neutral, p))
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            when(expanded, move || {
                                action_button(
                                    "收起名单",
                                    ButtonVariant::Ghost,
                                    true,
                                    move || expanded.set(false),
                                    p,
                                )
                            })
                            .otherwise(move || {
                                action_button(
                                    "授权设备",
                                    ButtonVariant::Secondary,
                                    true,
                                    move || expanded.set(true),
                                    p,
                                )
                            }),
                        )
                        .child(service_switch(
                            format!("{name}开关"),
                            move || row.with(|row| row.enabled),
                            move || !can_edit.get() || web_needs_setup.get(),
                            move |enabled| {
                                master_dispatch(Action::SetLocalServiceEnabled { service, enabled })
                            },
                            p,
                        )),
                ),
        )
        .child(when(web_needs_setup, move || {
            inline_note("请先在宿主中配置并启动 Web 服务。", Tone::Neutral, p)
        }))
        .child(when(expanded, move || {
            let dispatch = dispatch.clone();
            view()
                .flex_col()
                .gap(px(8.0))
                .child(when(
                    move || peers.with(Vec::is_empty),
                    move || inline_note("没有可加入白名单的远端设备。", Tone::Neutral, p),
                ))
                .child(each(
                    peers,
                    |peer| peer.id,
                    move |peer, _| {
                        let id = peer.with_untracked(|peer| peer.id);
                        let dispatch = dispatch.clone();
                        peer_row(id, move || peer.with(|peer| peer.name.clone()), p).child(
                            service_switch(
                                move || {
                                    peer.with(|peer| {
                                        Some(SharedString::from(format!(
                                            "允许 {} 使用{name} · {}",
                                            peer.name,
                                            short_node_id(&id.to_string())
                                        )))
                                    })
                                },
                                move || row.with(|row| row.peer_rules.get(&id) == Some(&true)),
                                move || !can_edit.get(),
                                move |allowed| {
                                    dispatch(Action::SetLocalServicePeerRule {
                                        service,
                                        peer: id,
                                        allowed,
                                    })
                                },
                                p,
                            ),
                        )
                    },
                ))
        }))
}

fn peer_row(id: NodeId, name: impl Fn() -> String + 'static, p: UiPalette) -> View {
    let expanded = signal(false);
    let id = id.to_string();
    let copy_id = id.clone();
    surface_box(p)
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            view()
                .flex_col()
                .gap(px(5.0))
                .min_w(px(0.0))
                .child(text(name).font_weight(FontWeight::MEDIUM))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            text(short_node_id(&id))
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        )
                        .child(
                            when(expanded, move || {
                                action_button(
                                    "收起节点 ID",
                                    ButtonVariant::Ghost,
                                    true,
                                    move || expanded.set(false),
                                    p,
                                )
                            })
                            .otherwise(move || {
                                action_button(
                                    "展开节点 ID",
                                    ButtonVariant::Ghost,
                                    true,
                                    move || expanded.set(true),
                                    p,
                                )
                            }),
                        )
                        .child(when(expanded, move || {
                            let copy_id = copy_id.clone();
                            labeled_icon_button(
                                UiIcon::Copy,
                                "复制节点 ID",
                                move || element::set_clipboard(copy_id.clone()),
                                p,
                            )
                        })),
                )
                .child(when(expanded, move || {
                    let id = id.clone();
                    node_id_text(move || id.clone(), p)
                })),
        )
}

fn serve_panel(
    rules: Memo<Option<Vec<ServeRuleSummary>>>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let rules = computed(move || rules.get().unwrap_or_default());
    let open = signal(false);
    let list_dispatch = dispatch.clone();

    view()
        .flex_col()
        .gap(px(10.0))
        .child(section_header("对外服务白名单", None, p))
        .child(when(
            move || rules.with(Vec::is_empty),
            move || {
                empty_state(
                    "暂无对外服务",
                    "可将本机回环地址上的服务开放给指定设备。",
                    p,
                )
            },
        ))
        .child(each(
            rules,
            |rule| rule.id.clone(),
            move |row, _| serve_rule_row(row, peers, live, list_dispatch.clone(), p),
        ))
        .child(
            when(open, move || {
                serve_form(peers, live, open, dispatch.clone(), p)
            })
            .otherwise(move || {
                action_button(
                    "新增本机对外服务白名单",
                    ButtonVariant::Primary,
                    true,
                    move || open.set(true),
                    p,
                )
                .disabled(move || !live.get())
                .self_start()
            }),
        )
}

fn serve_rule_row(
    rule: ReadSignal<ServeRuleSummary>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let id = rule.with_untracked(|rule| rule.id.clone());
    let toggle_id = id.clone();
    let toggle = dispatch.clone();
    let allowed = computed(move || {
        rule.with(|rule| {
            peers.with(|peers| {
                rule.allowed_peers
                    .iter()
                    .map(|&id| {
                        peers
                            .iter()
                            .find(|peer| peer.id == id)
                            .cloned()
                            .unwrap_or_else(|| PeerChoice {
                                id,
                                name: "未列出的设备".to_owned(),
                            })
                    })
                    .collect::<Vec<_>>()
            })
        })
    });
    let show_peers = signal(false);
    let confirm_remove = signal(false);
    let name = computed(move || rule.with(|rule| rule.name.clone()));
    card(p)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_col()
                        .gap(px(4.0))
                        .child(text(move || name.get()).font_weight(FontWeight::SEMIBOLD))
                        .child(
                            text(move || {
                                rule.with(|rule| {
                                    let protocol = match rule.protocol {
                                        ServeRuleProtocol::Tcp => "TCP",
                                        ServeRuleProtocol::Udp => "UDP",
                                        ServeRuleProtocol::WebTcp => "Web / TCP",
                                    };
                                    let status = if rule.enabled {
                                        "已开启"
                                    } else {
                                        "已停用"
                                    };
                                    format!("{protocol} · {} · {status}", rule.target)
                                })
                            })
                            .text_color(p.text_2),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(service_switch(
                            move || {
                                name.with(|name| {
                                    Some(SharedString::from(format!("对外服务 {name} 的开关")))
                                })
                            },
                            move || rule.with(|rule| rule.enabled),
                            move || !live.get(),
                            move |enabled| {
                                toggle(Action::SetServeRuleEnabled {
                                    id: toggle_id.clone(),
                                    enabled,
                                })
                            },
                            p,
                        ))
                        .child(when(
                            move || !confirm_remove.get(),
                            move || {
                                action_button(
                                    "删除",
                                    ButtonVariant::Danger,
                                    true,
                                    move || confirm_remove.set(true),
                                    p,
                                )
                                .disabled(move || !live.get())
                            },
                        )),
                ),
        )
        .child(when(confirm_remove, move || {
            let id = id.clone();
            let dispatch = dispatch.clone();
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(text("删除此规则将关闭经由它的访问。"))
                .child(
                    action_button(
                        "确认删除",
                        ButtonVariant::Danger,
                        true,
                        move || {
                            dispatch(Action::RemoveServeRule { id: id.clone() });
                            confirm_remove.set(false);
                        },
                        p,
                    )
                    .disabled(move || !live.get()),
                )
                .child(action_button(
                    "取消",
                    ButtonVariant::Secondary,
                    true,
                    move || confirm_remove.set(false),
                    p,
                ))
        }))
        .child(
            when(
                move || allowed.with(Vec::is_empty),
                move || badge("默认拒绝 · 未授权任何设备", Tone::Neutral, p),
            )
            .otherwise(move || {
                view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(dynamic(move || {
                        let show = show_peers.get();
                        let count = allowed.with(Vec::len);
                        let label = if show {
                            "收起名单".into()
                        } else {
                            format!("授权设备 · {count} 台")
                        };
                        action_button(
                            label,
                            ButtonVariant::Ghost,
                            true,
                            move || show_peers.set(!show),
                            p,
                        )
                        .self_start()
                    }))
                    .child(when(show_peers, move || {
                        each(
                            allowed,
                            |peer| peer.id,
                            move |peer, _| {
                                peer_row(
                                    peer.with_untracked(|peer| peer.id),
                                    move || peer.with(|peer| peer.name.clone()),
                                    p,
                                )
                            },
                        )
                    }))
            }),
        )
}

fn serve_form(
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    open: Signal<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let name = signal(String::new());
    let address = signal(String::new());
    let protocol = signal(ForwardProtocol::Tcp);
    let selected = signal(BTreeSet::<NodeId>::new());
    let ready = computed(move || live.get() && address.with(|text| !text.trim().is_empty()));
    card(p)
        .child(section_header("新增本机对外服务白名单", None, p))
        .child(field("服务名称（可选）", "例如：开发服务", name, p))
        .child(field("本机服务地址", "127.0.0.1:8080", address, p))
        .child(protocol_buttons(protocol, p))
        .child(inline_note(
            "使用带非零端口的数字回环地址。白名单留空时，任何设备都不能访问。",
            Tone::Neutral,
            p,
        ))
        .child(section_header("授权设备", None, p))
        .child(each(
            peers,
            |peer| peer.id,
            move |peer, _| {
                let id = peer.with_untracked(|peer| peer.id);
                peer_row(id, move || peer.with(|peer| peer.name.clone()), p).child(service_switch(
                    move || {
                        peer.with(|peer| {
                            Some(SharedString::from(format!(
                                "允许 {} 访问此服务 · {}",
                                peer.name,
                                short_node_id(&id.to_string())
                            )))
                        })
                    },
                    move || selected.with(|selected| selected.contains(&id)),
                    move || !live.get(),
                    move |allow| {
                        selected.update(|selected| {
                            if allow {
                                selected.insert(id);
                            } else {
                                selected.remove(&id);
                            }
                        })
                    },
                    p,
                ))
            },
        ))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(
                    action_button(
                        "保存白名单",
                        ButtonVariant::Primary,
                        true,
                        move || {
                            let target = address.with_untracked(|text| {
                                format!("{}://{}", protocol.get_untracked().as_str(), text.trim())
                            });
                            let label = name.with_untracked(|text| {
                                (!text.trim().is_empty()).then(|| text.trim().to_owned())
                            });
                            let allowed_peers = peers.with_untracked(|peers| {
                                selected.with_untracked(|selected| {
                                    peers
                                        .iter()
                                        .filter(|peer| selected.contains(&peer.id))
                                        .map(|peer| peer.id)
                                        .collect()
                                })
                            });
                            dispatch(Action::AddServeRule {
                                target,
                                label,
                                allowed_peers,
                            });
                        },
                        p,
                    )
                    .disabled(move || !ready.get()),
                )
                .child(action_button(
                    "收起",
                    ButtonVariant::Secondary,
                    true,
                    move || open.set(false),
                    p,
                )),
        )
}

fn forward_rule_row(
    rule: ReadSignal<ForwardRuleSummary>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let id = rule.with_untracked(|rule| rule.id.clone());
    card(p)
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            view()
                .flex_col()
                .gap(px(4.0))
                .child(
                    text(move || {
                        rule.with(|rule| {
                            format!(
                                "{} · {} → {}",
                                rule.protocol.to_ascii_uppercase(),
                                rule.bind_addr,
                                rule.target
                            )
                        })
                    })
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(badge("监听中", Tone::Green, p)),
        )
        .child(
            action_button(
                "停止转发",
                ButtonVariant::Secondary,
                true,
                move || dispatch(Action::StopForward { id: id.clone() }),
                p,
            )
            .disabled(move || !live.get()),
        )
}

fn forwarding_form(
    state: Signal<Snapshot>,
    peer: NodeId,
    available: Memo<bool>,
    open: Signal<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let bind = signal(String::new());
    let target = signal(String::new());
    let protocol = signal(ForwardProtocol::Tcp);
    let blocked = computed(move || {
        let service = match protocol.get() {
            ForwardProtocol::Tcp => AclService::TcpForward,
            ForwardProtocol::Udp => AclService::UdpForward,
        };
        state.with(|snapshot| {
            let row = remote_acl(snapshot)?
                .services
                .iter()
                .find(|row| row.provider == peer && row.service == service)?;
            if row.supported == Some(false) {
                Some("本机记录显示对端不支持此转发协议。")
            } else if row.enabled == Some(false) {
                Some("本机记录显示对端未开启此转发协议。")
            } else if !row.allowed {
                Some("本机记录显示未获此转发协议的对端授权。")
            } else {
                None
            }
        })
    });
    let ready = computed(move || {
        available.get()
            && blocked.with(Option::is_none)
            && bind.with(|text| !text.trim().is_empty())
            && target.with(|text| !text.trim().is_empty())
    });
    card(p)
        .child(section_header("添加端口转发", None, p))
        .child(field("本地监听地址", "127.0.0.1:18080", bind, p))
        .child(field("远端目标地址", "127.0.0.1:8080", target, p))
        .child(protocol_buttons(protocol, p))
        .child(inline_note(
            "两端均使用数字回环地址。远端目标端口不能为 0。",
            Tone::Neutral,
            p,
        ))
        .child(dynamic(move || {
            blocked.get().map(|note| inline_note(note, Tone::Amber, p))
        }))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(
                    action_button(
                        "开始监听",
                        ButtonVariant::Primary,
                        true,
                        move || {
                            dispatch(Action::StartForward {
                                peer,
                                bind_addr: bind.with_untracked(|text| text.trim().to_owned()),
                                target: target.with_untracked(|text| text.trim().to_owned()),
                                protocol: protocol.get_untracked(),
                            });
                        },
                        p,
                    )
                    .disabled(move || !ready.get()),
                )
                .child(action_button(
                    "收起",
                    ButtonVariant::Secondary,
                    true,
                    move || open.set(false),
                    p,
                )),
        )
}

fn remote_service_row(
    row: ReadSignal<RemoteAclServiceSummary>,
    can_edit: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let service = row.with_untracked(|row| row.service);
    let provider = row.with_untracked(|row| row.provider);
    let name = if service == AclService::Files {
        "文件传输"
    } else {
        service_name(service)
    };
    let status = computed(move || {
        row.with(|row| {
            (
                row.supported,
                row.enabled,
                row.allowed,
                row.saved_revision.is_some(),
            )
        })
    });
    card(p)
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_header(name, None, p))
                .child(dynamic(move || {
                    let (supported, enabled, allowed, saved) = status.get();
                    let capability = match supported {
                        Some(true) => "对端支持",
                        Some(false) => "对端不支持",
                        None => "对端能力未报告",
                    };
                    let availability = match enabled {
                        Some(true) => "对端已开",
                        Some(false) => "对端未开",
                        None => "对端开关未报告",
                    };
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child(badge(capability, Tone::Neutral, p))
                        .child(badge(availability, Tone::Neutral, p))
                        .child(badge(
                            if allowed {
                                "本机记录有授权"
                            } else {
                                "本机记录未获授权"
                            },
                            if allowed { Tone::Blue } else { Tone::Neutral },
                            p,
                        ))
                        .child(saved.then(|| badge("本机已记录版本", Tone::Neutral, p)))
                })),
        )
        .child(when(can_edit, move || {
            let dispatch = dispatch.clone();
            service_switch(
                format!("对端{name}授权本机"),
                move || row.with(|row| row.allowed),
                move || row.with(|row| row.supported == Some(false)),
                move |allowed| {
                    dispatch(Action::SetRemoteProviderPolicy {
                        provider,
                        service,
                        allowed,
                    })
                },
                p,
            )
        }))
}

fn field(
    label: &'static str,
    placeholder: &'static str,
    value: Signal<String>,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .gap(px(5.0))
        .child(text(label).text_color(p.text_2))
        .child(
            input()
                .label(label)
                .placeholder(placeholder)
                .value(move || value.get())
                .on_change(move |text: &str| value.set(text.to_owned()))
                .h(px(34.0))
                .px(px(10.0))
                .border_1()
                .border_color(p.border_strong)
                .rounded(px(RADIUS_SM))
                .bg(p.bg_card),
        )
}

fn protocol_buttons(value: Signal<ForwardProtocol>, p: UiPalette) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(text("协议").text_color(p.text_2))
        .children(
            [(ForwardProtocol::Tcp, "TCP"), (ForwardProtocol::Udp, "UDP")].map(
                |(protocol, label)| {
                    tab_button(label, false, None, move || value.set(protocol), p)
                        .selected(move || value.get() == protocol)
                        .selected_style(move |style| style.bg(p.accent_soft).text_color(p.accent))
                },
            ),
        )
}

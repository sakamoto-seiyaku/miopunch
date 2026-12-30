//! Host-backed service policy, Serve allowlists and local forward listeners.

use std::{collections::BTreeSet, rc::Rc};

use miocube_types::NodeId;
use nsh_base::{SwitchElement, input, switch};
use nsh_core::{element, prelude::*};

use crate::{
    devices_v3::{device_name, host_ready, network_available, node_id_text},
    node::{
        AclService, AclServiceSummary, Action, ForwardProtocol, ForwardRuleSummary,
        HostFeaturesSnapshot, LocalAclSnapshot, RemoteAclServiceSummary, RemoteAclSnapshot,
        ServeRuleProtocol, ServeRuleSummary, Snapshot,
    },
    ui_icons::*,
    ui_kit::*,
};

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub(super) fn android_watch_desktop(peer: String, label: String, message: Signal<String>) {
    let Ok(peer) = peer.parse() else {
        message.set("设备 ID 无效。".into());
        return;
    };
    run_android_action(
        message,
        "正在连接远程桌面…",
        "",
        crate::android_stream_viewer::open_remote_desktop_stream(peer, label),
    );
}

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub(super) fn android_send_file(peer: String, message: Signal<String>) {
    let Ok(peer) = peer.parse() else {
        message.set("设备 ID 无效。".into());
        return;
    };
    run_android_action(
        message,
        "请选择要发送的文件。",
        "已提交文件发送任务。",
        crate::android_bridge::send_picked_file(crate::shares::FilePick::Send(peer)),
    );
}

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub(super) fn android_reselect_file(task: String, message: Signal<String>) {
    run_android_action(
        message,
        "请重新选择原文件。",
        "已提交原任务的续传请求。",
        crate::android_bridge::send_picked_file(crate::shares::FilePick::Reselect(task)),
    );
}

#[cfg(all(target_os = "android", feature = "host-runtime"))]
fn run_android_action(
    message: Signal<String>,
    pending: &str,
    success: &'static str,
    operation: impl std::future::Future<Output = Result<(), String>> + Send + 'static,
) {
    message.set(pending.into());
    let task = crate::android_bridge::runtime().spawn(operation);
    spawn(async move {
        let feedback = match task.await {
            Ok(Ok(())) => success.into(),
            Ok(Err(error)) => error,
            Err(_) => "Android 操作已中断。".into(),
        };
        let _ = message.try_set(feedback);
    });
}

pub fn local_services_view(
    state: Signal<Snapshot>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> AnyElement {
    use AclService::*;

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
        state.with(|snapshot| features(snapshot).and_then(|features| features.serve_rules.clone()))
    });
    let has_serve_inventory = computed(move || serve_rules.with(Option::is_some));
    view().label("本机服务与白名单")
        .flex_col()
        .gap(px(16.0))
        .child(helper_text(
            "默认拒绝未列入白名单的设备。关闭服务会保留白名单；重新开启后，只有已授权设备可以访问。",
            p,
        ))
        .child(when(move || services.with(Vec::is_empty), move || {
            row_list(p).child(empty_local_services(local, p))
        }))
        .child(local_service_group(
            "日常协作共享", &[DesktopStream, DesktopInput, Clipboard, Files, Notifications],
            services, peers, live, dispatch.clone(), p,
        ))
        .child(local_service_group(
            "进阶开发共享", &[TcpForward, UdpForward, Terminal, Web],
            services, peers, live, dispatch.clone(), p,
        ))
        .child(
            when(has_serve_inventory, move || {
                serve_panel(serve_rules, peers, live, dispatch.clone(), p)
            })
            .otherwise(move || {
                section("本机暴露端口白名单", p).child(row_list(p).child(message_row(
                    "对外服务白名单不可用", "等待宿主报告已配置的规则。", p,
                )))
            }),
        )
        .into_element()
}

fn local_service_group(
    title: &'static str,
    order: &'static [AclService],
    services: Memo<Vec<AclServiceSummary>>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> AnyElement {
    let rows = computed(move || {
        services.with(|rows| {
            order
                .iter()
                .filter_map(|kind| rows.iter().find(|row| row.service == *kind).cloned())
                .collect::<Vec<_>>()
        })
    });
    when(
        move || !rows.with(Vec::is_empty),
        move || {
            let dispatch = dispatch.clone();
            section(title, p).child(row_list(p).child(each(
                rows,
                |row| row.service.as_str(),
                move |row, index| local_service_row(row, index, peers, live, dispatch.clone(), p),
            )))
        },
    )
    .into_element()
}

fn section(title: &'static str, p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(8.0))
        .child(section_block_header(title, p))
}

fn helper_text(message: &'static str, p: UiPalette) -> Text {
    text(message).text_size(px(12.0)).text_color(p.text_3)
}

fn row_title(label: &'static str, p: UiPalette) -> Text {
    text(label)
        .text_size(px(13.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_1)
}

fn message_row(title: &'static str, detail: &'static str, p: UiPalette) -> View {
    row_item(p, false).child(
        view()
            .flex_col()
            .gap(px(3.0))
            .child(row_title(title, p))
            .child(helper_text(detail, p)),
    )
}

// A top divider follows the keyed row when its position changes. Sub-rows
// carry their own top divider so the last visible row never has a double edge.
fn list_row(index: ReadSignal<usize>, p: UiPalette) -> View {
    row_item(p, false)
        .border_t(move || px(if index.get() == 0 { 0.0 } else { 1.0 }))
        .border_color(p.border)
}

fn sub_row(p: UiPalette) -> View {
    row_sub_item(p, false).border_t_1().border_color(p.border)
}

fn row_controls() -> View {
    view().flex_row().flex_wrap().items_center().gap(px(6.0))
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
    let add = when(
        move || has_inventory.get() && !form_open.get(),
        move || {
            action_button_sm(
                "添加端口转发",
                ButtonVariant::Secondary,
                p,
                move || form_open.set(true),
            )
            .disabled(move || !available.get())
        },
    );
    let list_dispatch = dispatch.clone();
    let listeners = row_list(p)
        .child(when(
            move || !has_inventory.get(),
            move || {
                message_row(
                    "端口转发不可用",
                    "当前宿主尚未报告可管理的本机监听列表。",
                    p,
                )
            },
        ))
        .child(when(
            move || has_inventory.get() && rules.with(Vec::is_empty),
            move || message_row("暂无端口转发", "此设备没有正在监听的本机转发。", p),
        ))
        .child(each(
            rules,
            |rule| rule.id.clone(),
            move |rule, index| forward_rule_row(rule, index, live, list_dispatch.clone(), p),
        ))
        .child(when(
            move || has_inventory.get() && form_open.get(),
            move || forwarding_form(state, peer, available, form_open, dispatch.clone(), p),
        ));

    view()
        .flex_col()
        .gap(px(16.0))
        .child(section("对方已开放的服务（白名单）", p).child(
            row_list(p).child(
                row_item(p, false).child(helper_text("当前宿主未报告对端开放的服务清单。", p)),
            ),
        ))
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(
                    row_controls()
                        .justify_between()
                        .child(section_block_header("本机端口转发", p))
                        .child(add),
                )
                .child(helper_text(
                    "监听中只表示本机端口已绑定。对端是否放行、目标是否可达，要以实际连接为准。",
                    p,
                ))
                .child(listeners),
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

    let local = computed(move || state.with(|snapshot| local_acl(snapshot).cloned()));
    let local_rows = computed(move || {
        local.with(|acl| {
            acl.as_ref()
                .map_or_else(Vec::new, |acl| acl.services.clone())
        })
    });

    let local_list = row_list(p)
        .child(when(
            move || local_rows.with(Vec::is_empty),
            move || empty_local_services(local, p),
        ))
        .child(each(
            local_rows,
            |row| row.service.as_str(),
            move |row, index| {
                let name = row.with_untracked(|row| local_service_name(row.service));
                list_row(index, p)
                    .child(row_title(name, p))
                    .child(dynamic(move || {
                        row.with(|row| {
                            let allowed = row.peer_rules.get(&peer) == Some(&true);
                            row_controls()
                                .child(local_status(row.supported, row.enabled, p))
                                .child(badge(
                                    if allowed {
                                        "已授权此设备"
                                    } else {
                                        "未授权此设备"
                                    },
                                    if allowed { Tone::Blue } else { Tone::Neutral },
                                    p,
                                ))
                        })
                    }))
            },
        ));
    let remote_list = row_list(p)
        .child(when(
            move || services.with(Vec::is_empty),
            move || {
                dynamic(move || {
                    if acl.with(Option::is_none) {
                        message_row("对端权限状态不可用", "刷新以读取本机已保存的权限记录。", p)
                    } else {
                        message_row(
                            "暂无此设备的服务记录",
                            "本机尚未观察到此设备的服务能力或权限。",
                            p,
                        )
                    }
                })
            },
        ))
        .child(each(
            services,
            |row| row.service.as_str(),
            move |row, index| remote_service_row(row, index, can_edit, edit_dispatch.clone(), p),
        ));
    let refresh = action_button_sm("刷新权限", ButtonVariant::Secondary, p, move || {
        dispatch(Action::QueryRemoteProviderPolicies)
    })
    .disabled(move || !live.get());

    view()
        .flex_col()
        .gap(px(16.0))
        .child(section("本机对这台设备的授权", p).child(local_list))
        .child(view().flex_col().gap(px(8.0))
            .child(row_controls().justify_between()
                .child(section_block_header("对端服务权限", p))
                .child(refresh))
            .child(helper_text(
                "这里显示本机账本观察到的能力、开关和授权。已在本机保存的版本不代表对端已经应用，也不代表链路可达。", p))
            .child(remote_list)
            .child(helper_text(
                "可用服务由提供端宿主决定。只有本网络管理员可修改远端设备对本机的授权；授权不会开启对端服务。", p)))
        .into_element()
}

fn empty_local_services(local: Memo<Option<LocalAclSnapshot>>, p: UiPalette) -> AnyElement {
    dynamic(move || {
        if local.with(Option::is_none) {
            message_row("本机权限状态不可用", "等待宿主报告本机服务和白名单。", p)
        } else {
            message_row("暂无本机服务", "宿主未列出可管理的服务。", p)
        }
    })
}

fn features(snapshot: &Snapshot) -> Option<&HostFeaturesSnapshot> {
    snapshot.host_features.as_ref()
}

fn local_acl(snapshot: &Snapshot) -> Option<&LocalAclSnapshot> {
    if snapshot.guest_mode {
        return None;
    }
    features(snapshot)?.local_acl.as_ref()
}

fn remote_acl(snapshot: &Snapshot) -> Option<&RemoteAclSnapshot> {
    if snapshot.guest_mode {
        return None;
    }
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
        AclService::Notifications => "通知同步",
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
        AclService::Notifications => "共享本机通知",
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

pub(super) fn service_switch(
    label: impl IntoReactive<Option<SharedString>>,
    checked: impl IntoReactive<bool>,
    disabled: impl IntoReactive<bool>,
    change: impl Fn(bool) + 'static,
    p: UiPalette,
) -> SwitchElement {
    // The host snapshot is the source of truth, including after failed writes.
    switch()
        .when(cfg!(target_os = "android"), |switch| {
            switch
                .min_h(px(control_height(0.0)))
                .min_w(px(control_height(0.0)))
        })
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

fn local_status(supported: bool, enabled: bool, p: UiPalette) -> View {
    let (label, tone) = if !supported {
        ("此宿主不支持", Tone::Neutral)
    } else if enabled {
        ("已开启", Tone::Green)
    } else {
        ("已关闭", Tone::Neutral)
    };
    badge(label, tone, p)
}

fn local_service_row(
    row: ReadSignal<AclServiceSummary>,
    index: ReadSignal<usize>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> [AnyElement; 2] {
    let service = row.with_untracked(|row| row.service);
    let name = local_service_name(service);
    let expanded = signal(false);
    let can_edit = computed(move || {
        live.get() && row.with(|row| row.supported || service == AclService::Notifications)
    });
    // The host can report Web capability without a configured provider. Its
    // generic service RPC can stop Web, but starting it requires host setup.
    let web_needs_setup =
        computed(move || service == AclService::Web && !row.with(|row| row.enabled));
    let (icon, description) = match service {
        AclService::DesktopStream => (UiIcon::Monitor, "观看本机桌面"),
        AclService::DesktopInput => (UiIcon::CrossScreen, "从其他屏幕接入键鼠"),
        AclService::Files => (UiIcon::File, "接收设备发送的文件"),
        AclService::Notifications => (UiIcon::Mobile, "仅向已授权的成员设备同步新通知"),
        AclService::Clipboard => (UiIcon::Clipboard, "与设备同步剪贴板"),
        AclService::Terminal => (UiIcon::Terminal, "访问本机命令行"),
        AclService::TcpForward => (UiIcon::Link, "转发白名单中的 TCP 端口"),
        AclService::UdpForward => (UiIcon::Link, "转发白名单中的 UDP 端口"),
        AclService::Web => (UiIcon::Server, "访问本机开放的网页"),
    };
    let master_dispatch = dispatch.clone();

    let header = list_row(index, p)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    view()
                        .size(px(28.0))
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .rounded(px(RADIUS_SM))
                        .bg(p.bg_subtle)
                        .child(icon_view(icon, 16.0, p.text_2)),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(3.0))
                        .child(row_title(name, p))
                        .child(
                            row_controls()
                                .child(text(description).text_size(px(12.0)).text_color(p.text_2))
                                .child(helper_text("·", p))
                                .child(
                                    text(move || {
                                        row.with(|row| {
                                            let grants = row
                                                .peer_rules
                                                .values()
                                                .filter(|&&allowed| allowed)
                                                .count();
                                            if grants == 0 {
                                                "默认拒绝".to_owned()
                                            } else {
                                                format!("{grants} 台已授权")
                                            }
                                        })
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        )
                        .child(when(web_needs_setup, move || {
                            helper_text("请先在宿主中配置并启动 Web 服务。", p)
                        })),
                ),
        )
        .child(
            row_controls()
                .child(dynamic(move || {
                    row.with(|row| local_status(row.supported, row.enabled, p))
                }))
                .child(
                    when(expanded, move || {
                        action_button_xs("收起名单", ButtonVariant::Ghost, p, move || {
                            expanded.set(false)
                        })
                    })
                    .otherwise(move || {
                        action_button_xs("授权设备", ButtonVariant::Secondary, p, move || {
                            expanded.set(true)
                        })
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
        );
    let authorization = when(expanded, move || {
        let dispatch = dispatch.clone();
        [
            when(
                move || peers.with(Vec::is_empty),
                move || sub_row(p).child(helper_text("没有可加入白名单的远端设备。", p)),
            )
            .into_element(),
            each(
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
            ),
        ]
    });
    [header.into_element(), authorization.into_element()]
}

fn peer_row(id: NodeId, name: impl Fn() -> String + 'static, p: UiPalette) -> View {
    let expanded = signal(false);
    let id = id.to_string();
    let copy_id = id.clone();
    sub_row(p).child(
        view()
            .flex_col()
            .gap(px(5.0))
            .min_w(px(0.0))
            .child(
                text(name)
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD),
            )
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
                            action_button_xs(
                                "收起节点 ID",
                                ButtonVariant::Ghost,
                                p,
                                move || expanded.set(false),
                            )
                        })
                        .otherwise(move || {
                            action_button_xs(
                                "展开节点 ID",
                                ButtonVariant::Ghost,
                                p,
                                move || expanded.set(true),
                            )
                        }),
                    )
                    .child(when(expanded, move || {
                        let copy_id = copy_id.clone();
                        action_button_xs("复制节点 ID", ButtonVariant::Ghost, p, move || {
                            { let _ = element::set_clipboard_text(copy_id.clone()); }
                        })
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
    let open = signal(false);
    let list_dispatch = dispatch.clone();

    view()
        .flex_col()
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .justify_between()
                .items_center()
                .gap(px(8.0))
                .child(section_block_header("本机暴露端口白名单", p))
                .child(when(
                    move || !open.get(),
                    move || {
                        action_button_sm(
                            "新增本机对外服务白名单",
                            ButtonVariant::Secondary,
                            p,
                            move || open.set(true),
                        )
                        .disabled(move || !live.get())
                    },
                )),
        )
        .child(
            row_list(p)
                .label("对外服务白名单")
                .child(when(
                    move || rules.with(|rules| rules.as_ref().is_some_and(Vec::is_empty)),
                    move || {
                        message_row(
                            "暂无对外服务",
                            "可将本机回环地址上的服务开放给指定设备。",
                            p,
                        )
                    },
                ))
                .child(each(
                    computed(move || rules.get().unwrap_or_default()),
                    |rule| rule.id.clone(),
                    move |rule, index| {
                        serve_rule_row(rule, index, peers, live, list_dispatch.clone(), p)
                    },
                ))
                .child(when(open, move || {
                    serve_form(peers, live, open, dispatch.clone(), p)
                })),
        )
}

fn form_strip(p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(8.0))
        .px(px(16.0))
        .py(px(10.0))
        .border_t_1()
        .border_color(p.border)
        .bg(p.bg_canvas)
}

fn serve_rule_row(
    rule: ReadSignal<ServeRuleSummary>,
    index: ReadSignal<usize>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> [AnyElement; 3] {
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
    let header = list_row(index, p)
        .child(
            view()
                .flex_col()
                .gap(px(4.0))
                .child(
                    text(move || name.get())
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD),
                )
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
                            let master = if rule.master_enabled { "开" } else { "关" };
                            format!(
                                "{protocol} · {} · 规则{status} · 协议总开关：{master}",
                                rule.target
                            )
                        })
                    })
                    .text_size(px(12.0))
                    .text_color(p.text_2),
                ),
        )
        .child(
            row_controls()
                .child(
                    when(
                        move || allowed.with(Vec::is_empty),
                        move || badge("默认拒绝 · 未授权任何设备", Tone::Neutral, p),
                    )
                    .otherwise(move || {
                        dynamic(move || {
                            let show = show_peers.get();
                            let count = allowed.with(Vec::len);
                            let label = if show {
                                "收起名单".into()
                            } else {
                                format!("授权设备 · {count} 台")
                            };
                            action_button_xs(label, ButtonVariant::Ghost, p, move || {
                                show_peers.set(!show)
                            })
                        })
                    }),
                )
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
                        action_button_xs("删除", ButtonVariant::Danger, p, move || {
                            confirm_remove.set(true)
                        })
                        .disabled(move || !live.get())
                    },
                )),
        );
    let confirmation = when(confirm_remove, move || {
        let id = id.clone();
        let dispatch = dispatch.clone();
        sub_row(p)
            .child(text("删除此规则将关闭经由它的访问。"))
            .child(
                action_button_xs("确认删除", ButtonVariant::Danger, p, move || {
                    dispatch(Action::RemoveServeRule { id: id.clone() });
                    confirm_remove.set(false);
                })
                .disabled(move || !live.get()),
            )
            .child(action_button_xs(
                "取消",
                ButtonVariant::Secondary,
                p,
                move || confirm_remove.set(false),
            ))
    });
    let peer_list = when(
        move || show_peers.get() && !allowed.with(Vec::is_empty),
        move || {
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
        },
    );
    [
        header.into_element(),
        confirmation.into_element(),
        peer_list.into_element(),
    ]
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
    form_strip(p)
        .child(row_title("新增本机对外服务白名单", p))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(10.0))
                .child(field("服务名称（可选）", "例如：开发服务", name, p))
                .child(field("本机服务地址", "127.0.0.1:8080", address, p)),
        )
        .child(protocol_buttons(protocol, p))
        .child(helper_text(
            "使用带非零端口的数字回环地址。白名单留空时，任何设备都不能访问。",
            p,
        ))
        .child(section_block_header("授权设备", p))
        .child(each(
            peers,
            |peer| peer.id,
            move |peer, _| {
                let id = peer.with_untracked(|peer| peer.id);
                peer_row(id, move || peer.with(|peer| peer.name.clone()), p)
                    .px(px(0.0))
                    .child(service_switch(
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
                    action_button_sm("保存白名单", ButtonVariant::Primary, p, move || {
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
                    })
                    .disabled(move || !ready.get()),
                )
                .child(action_button_sm(
                    "收起",
                    ButtonVariant::Secondary,
                    p,
                    move || open.set(false),
                )),
        )
}

fn forward_rule_row(
    rule: ReadSignal<ForwardRuleSummary>,
    index: ReadSignal<usize>,
    live: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let id = rule.with_untracked(|rule| rule.id.clone());
    list_row(index, p)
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
            .text_size(px(13.5))
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(
            row_controls().child(badge("监听中", Tone::Green, p)).child(
                action_button_xs("停止转发", ButtonVariant::Secondary, p, move || {
                    dispatch(Action::StopForward { id: id.clone() })
                })
                .disabled(move || !live.get()),
            ),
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
    form_strip(p)
        .child(row_title("添加端口转发", p))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(10.0))
                .child(field("本地监听地址", "127.0.0.1:18080", bind, p))
                .child(field("远端目标地址", "127.0.0.1:8080", target, p)),
        )
        .child(protocol_buttons(protocol, p))
        .child(helper_text(
            "两端均使用数字回环地址。远端目标端口不能为 0。",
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
                    action_button_sm("开始监听", ButtonVariant::Primary, p, move || {
                        dispatch(Action::StartForward {
                            peer,
                            bind_addr: bind.with_untracked(|text| text.trim().to_owned()),
                            target: target.with_untracked(|text| text.trim().to_owned()),
                            protocol: protocol.get_untracked(),
                        });
                    })
                    .disabled(move || !ready.get()),
                )
                .child(action_button_sm(
                    "收起",
                    ButtonVariant::Secondary,
                    p,
                    move || open.set(false),
                )),
        )
}

fn remote_service_row(
    row: ReadSignal<RemoteAclServiceSummary>,
    index: ReadSignal<usize>,
    can_edit: Memo<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let service = row.with_untracked(|row| row.service);
    let name = if service == AclService::Files {
        "文件传输"
    } else {
        service_name(service)
    };
    let details = dynamic(move || {
        row.with(|row| {
            let capability = match row.supported {
                Some(true) => "对端支持",
                Some(false) => "对端不支持",
                None => "对端能力未报告",
            };
            let availability = match row.enabled {
                Some(true) => "对端已开",
                Some(false) => "对端未开",
                None => "对端开关未报告",
            };
            row_controls()
                .child(helper_text(capability, p))
                .child(helper_text("·", p))
                .child(helper_text(availability, p))
                .child(
                    row.saved_revision
                        .is_some()
                        .then(|| helper_text("本机已记录版本", p)),
                )
        })
    });
    list_row(index, p)
        .child(
            view()
                .flex_col()
                .gap(px(3.0))
                .child(row_title(name, p))
                .child(details),
        )
        .child(
            row_controls()
                .child(dynamic(move || {
                    let allowed = row.with(|row| row.allowed);
                    badge(
                        if allowed {
                            "本机记录有授权"
                        } else {
                            "本机记录未获授权"
                        },
                        if allowed { Tone::Blue } else { Tone::Neutral },
                        p,
                    )
                }))
                .child(when(can_edit, move || {
                    let dispatch = dispatch.clone();
                    service_switch(
                        format!("对端{name}授权本机"),
                        move || row.with(|row| row.allowed),
                        move || row.with(|row| row.supported == Some(false)),
                        move |allowed| {
                            let observed = row.get_untracked();
                            dispatch(Action::SetRemoteProviderPolicy {
                                provider: observed.provider,
                                service: observed.service,
                                target: crate::node::RemotePolicyTarget::LocalHost,
                                allowed,
                                expected_revision: observed.saved_revision,
                            })
                        },
                        p,
                    )
                })),
        )
}

fn field(
    label: &'static str,
    placeholder: &'static str,
    value: Signal<String>,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .gap(px(4.0))
        .w(px(180.0))
        .min_w(px(0.0))
        .flex_grow(1.0)
        .child(text(label).text_size(px(12.0)).text_color(p.text_2))
        .child(
            input()
                .label(label)
                .placeholder(placeholder)
                .value(move || value.get())
                .on_change(move |text: &str| value.set(text.to_owned()))
                .h(px(30.0))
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

//! Peer-scoped detail shell. Files and diagnostics are mounted only for the selected tab.

use std::rc::Rc;

use nsh_base::input;
use nsh_core::{element, prelude::*};

use crate::{
    device_services_v3::{forwarding_view, local_services_view, remote_acl_view, service_name},
    devices_v3::{
        DeviceActions, DeviceDetailTab, DeviceVirtualAddresses, canonical_id, device_connection,
        device_mark, device_name, device_virtual_addresses, host_ready, labeled_icon_button,
        node_id_text, remote_action_available, remote_buttons,
    },
    node::{AclService, Action, Device, RuntimeMode, Snapshot},
    ui_icons::UiIcon,
    ui_kit::*,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DeviceDetailMode {
    #[default]
    Member,
    /// The shell must use the live guest grant's provider as the detail peer,
    /// and unmount this route on expiry or revocation.
    #[allow(
        dead_code,
        reason = "The host snapshot does not yet expose guest route metadata"
    )]
    Guest {
        service: AclService,
        expires_at: String,
    },
}

#[derive(Clone)]
pub struct DeviceDetailCallbacks {
    pub actions: DeviceActions,
    pub developer_debug: Signal<bool>,
    pub service_tools: Rc<dyn Fn() -> View>,
    pub notifications: Rc<dyn Fn(&str) -> AnyElement>,
    pub back: Rc<dyn Fn()>,
    /// Handle guest mode explicitly; this slot must not mount the member workbench for guests.
    pub files: Rc<dyn Fn(&str, &DeviceDetailMode) -> AnyElement>,
    pub diagnostics: Rc<dyn Fn(&str) -> AnyElement>,
    pub links: Rc<dyn Fn(&str) -> AnyElement>,
}

/// Mount one view per peer and mode. Keep `selected_tab` in the shell so the
/// same route can be entered from the Devices grid, Explorer or a deep link.
pub fn device_detail_view(
    state: Signal<Snapshot>,
    peer_id: String,
    mode: DeviceDetailMode,
    selected_tab: Signal<DeviceDetailTab>,
    callbacks: DeviceDetailCallbacks,
    p: UiPalette,
) -> AnyElement {
    let identity = peer_id.clone();
    let device = computed(move || {
        state.with(|snapshot| {
            snapshot
                .devices
                .iter()
                .find(|row| row.id == identity)
                .cloned()
        })
    });
    let local = computed(move || device.with(|device| device.as_ref().is_some_and(|row| row.own)));
    let guest = matches!(&mode, DeviceDetailMode::Guest { .. });
    let active_tab = computed(move || {
        let selection = selected_tab.get();
        if detail_tabs(guest, local.get())
            .iter()
            .any(|(tab, _)| *tab == selection)
        {
            selection
        } else {
            DeviceDetailTab::Overview
        }
    });
    let back = callbacks.back.clone();
    let header_actions = callbacks.actions.clone();
    let expanded = signal(false);
    let pane_peer = peer_id.clone();
    let pane_mode = mode.clone();
    let can_render = computed(move || {
        device.with(|device| match device {
            Some(row) => !guest || !row.own,
            // A restricted provider need not be present in the member list.
            None => guest,
        })
    });

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .child(
            view()
                .flex_col()
                .flex_shrink_0()
                .gap(px(10.0))
                .px(px(24.0))
                .pt(px(14.0))
                .border_b_1()
                .pb(px(0.0))
                .border_color(p.border)
                .bg(p.bg_card)
                .child((!guest).then(|| {
                    link_button("← 返回全部设备", p.accent, p, move || back()).self_start()
                }))
                .child(when(can_render, move || {
                    detail_header(state, device, peer_id.clone(), guest, selected_tab, header_actions.clone(), p)
                }))
                .child(when(can_render, move || {
                    dynamic(move || {
                        let tabs = detail_tabs(guest, local.get());
                        let selected = active_tab.get();
                        underline_tab_bar(p)
                            .role(AccessibilityRole::Tablist)
                            .children(tabs.iter().map(|&(id, label)| {
                                underline_tab_button(label, selected == id, 0, p, move || selected_tab.set(id))
                                    .role(Some(AccessibilityRole::Tab))
                            }))
                    })
                })),
        )
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.0))
                .child(
                    view()
                        .flex_col()
                        .gap(px(18.0))
                        .px(px(24.0))
                        .py(px(16.0))
                        .child(
                            when(can_render, move || {
                                let callbacks = callbacks.clone();
                                let peer_id = pane_peer.clone();
                                let mode = pane_mode.clone();
                                // Only selection or route type changes remount the pane;
                                // live snapshots update the controls inside the pane.
                                dynamic(move || match active_tab.get() {
                                    DeviceDetailTab::Overview => view().flex_col().gap(px(14.0))
                                        .child(overview(
                                            state, device, peer_id.clone(), &mode, selected_tab,
                                            expanded, callbacks.developer_debug, p,
                                        ))
                                        .child((!guest).then(|| (callbacks.notifications)(&peer_id)))
                                        .into_element(),
                                    DeviceDetailTab::LocalServices => {
                                        view()
                                            .flex_col()
                                            .gap(px(12.0))
                                            .child((callbacks.service_tools)())
                                            .child(local_services_view(state, callbacks.actions.dispatch.clone(), p))
                                            .into_element()
                                    }
                                    DeviceDetailTab::Files => {
                                        if matches!(&mode, DeviceDetailMode::Guest { service, .. } if *service != AclService::Files) {
                                            inline_note("此访客链接未授予文件访问权限。", Tone::Neutral, p).into_element()
                                        } else {
                                            (callbacks.files)(&peer_id, &mode)
                                        }
                                    }
                                    DeviceDetailTab::Forwarding => match peer_id.parse() {
                                        Ok(peer) => forwarding_view(state, peer, callbacks.actions.dispatch.clone(), p),
                                        Err(_) => invalid_peer(p),
                                    },
                                    DeviceDetailTab::ConnectionAcl => match peer_id.parse() {
                                        Ok(peer) => view()
                                            .flex_col()
                                            .gap(px(18.0))
                                            .child(remote_acl_view(state, peer, callbacks.actions.dispatch.clone(), p))
                                            .child((callbacks.links)(&peer_id))
                                            .into_element(),
                                        Err(_) => invalid_peer(p),
                                    },
                                    DeviceDetailTab::Diagnostics => (callbacks.diagnostics)(&peer_id),
                                })
                            })
                            .otherwise(move || empty_state("设备不可用", "此设备不在当前会话的设备列表中。", p)),
                        ),
                ),
        )
        .into_element()
}

fn detail_tabs(guest: bool, local: bool) -> &'static [(DeviceDetailTab, &'static str)] {
    use DeviceDetailTab::*;
    if guest {
        &[(Overview, "概览"), (Files, "文件")]
    } else if local {
        &[
            (Overview, "概览"),
            (LocalServices, "开放服务"),
            (Diagnostics, "诊断与身份"),
        ]
    } else {
        &[
            (Overview, "概览"),
            (Files, "文件"),
            (Forwarding, "端口转发"),
            (ConnectionAcl, "连接与权限"),
        ]
    }
}

fn invalid_peer(p: UiPalette) -> AnyElement {
    inline_note("无法识别此设备的节点 ID。", Tone::Amber, p).into_element()
}

fn detail_header(
    state: Signal<Snapshot>,
    device: Memo<Option<Device>>,
    peer_id: String,
    guest: bool,
    tab: Signal<DeviceDetailTab>,
    actions: DeviceActions,
    p: UiPalette,
) -> View {
    let local = computed(move || !guest && device.with(|d| d.as_ref().is_some_and(|d| d.own)));
    let rename = signal(false);
    let name = computed(move || {
        device.with(|d| {
            d.as_ref()
                .map_or_else(|| "受邀设备".to_owned(), device_name)
        })
    });
    let dispatch = actions.dispatch.clone();
    let identity = view()
        .flex_col()
        .min_w(px(0.0))
        .gap(px(2.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    when(
                        move || local.get() && rename.get(),
                        move || {
                            rename_form(state, name.get_untracked(), rename, dispatch.clone(), p)
                        },
                    )
                    .otherwise(move || {
                        text(move || name.get())
                            .text_size(px(17.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_1)
                    }),
                )
                .child(dynamic(move || {
                    if guest {
                        badge("访客受限会话", Tone::Amber, p)
                    } else if local.get() {
                        badge("本机", Tone::Blue, p)
                    } else {
                        badge("远端设备", Tone::Neutral, p)
                    }
                })),
        )
        .child(
            text(move || {
                device.with(|d| {
                    d.as_ref().map_or_else(
                        || "仅限受邀服务".to_owned(),
                        |d| {
                            let (status, _, _) = state.with(|s| device_connection(s, d));
                            if d.own {
                                format!("{} · {status}", device_os(d))
                            } else {
                                status
                            }
                        },
                    )
                })
            })
            .text_size(px(12.0))
            .text_color(p.text_2),
        );
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            view()
                .flex_row()
                .min_w(px(0.0))
                .items_center()
                .gap(px(12.0))
                .child(dynamic(move || {
                    device.with(|d| {
                        let mark = match d {
                            Some(d) => {
                                device_mark(d.own, state.with(|s| device_connection(s, d).2), p)
                            }
                            None => device_mark(false, None, p),
                        };
                        mark.size(px(42.0))
                    })
                }))
                .child(identity),
        )
        .child((!guest).then(|| {
            when(local, move || {
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(action_button_sm(
                        "管理服务",
                        ButtonVariant::Primary,
                        p,
                        move || tab.set(DeviceDetailTab::LocalServices),
                    ))
                    .child(when(
                        move || !rename.get(),
                        move || {
                            action_button_xs("修改名称", ButtonVariant::Ghost, p, move || {
                                rename.set(true)
                            })
                            .disabled(move || !state.with(host_ready))
                        },
                    ))
            })
            .otherwise(move || {
                let peer = peer_id.clone();
                let available = move |service| {
                    state.with(|s| {
                        device.with(|d| {
                            d.as_ref()
                                .is_some_and(|d| remote_action_available(s, d, service))
                        })
                    })
                };
                remote_buttons(
                    &actions,
                    move || peer.clone(),
                    move || available(AclService::DesktopStream),
                    move || available(AclService::Files),
                    p,
                )
            })
        }))
}

fn device_os(device: &Device) -> &'static str {
    if !device.own {
        return "未报告";
    }
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        "android" => "Android",
        os => os,
    }
}

fn node_identity_row(peer: &str, expanded: Signal<bool>, p: UiPalette) -> View {
    let id = canonical_id(peer);
    let copy_id = id.clone();
    row_item(p, false)
        .child(
            text(format!("节点 ID：{}", short_node_id(&id)))
                .font_family("monospace")
                .text_size(px(12.5))
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    when(expanded, move || {
                        action_button_xs("收起节点 ID", ButtonVariant::Ghost, p, move || {
                            expanded.set(false)
                        })
                    })
                    .otherwise(move || {
                        action_button_xs("展开节点 ID", ButtonVariant::Ghost, p, move || {
                            expanded.set(true)
                        })
                    }),
                )
                .child(action_button_xs(
                    "复制节点 ID",
                    ButtonVariant::Secondary,
                    p,
                    move || { let _ = element::set_clipboard_text(copy_id.clone()); },
                )),
        )
        .child(when(expanded, move || {
            let id = id.clone();
            node_id_text(move || id.clone(), p)
                .font_family("monospace")
                .w_full()
        }))
}

fn rename_form(
    state: Signal<Snapshot>,
    name: String,
    open: Signal<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    #[derive(PartialEq)]
    enum RequestedName {
        Alias(String),
        System,
    }

    let draft = signal(name);
    let submitted = signal(None::<RequestedName>);
    let ready =
        computed(move || state.with(host_ready) && draft.with(|name| !name.trim().is_empty()));
    effect(move || {
        let saved = submitted.with(|submitted| {
            submitted.as_ref().is_some_and(|choice| {
                state.with(|snapshot| match choice {
                    RequestedName::Alias(name) => {
                        snapshot.has_device_alias && snapshot.display_name.as_ref() == Some(name)
                    }
                    RequestedName::System => host_ready(snapshot) && !snapshot.has_device_alias,
                })
            })
        });
        if saved {
            open.set(false);
        }
    });
    let dispatch_system = dispatch.clone();
    let save = move || {
        if ready.get_untracked() {
            let name = draft.with_untracked(|name| name.trim().to_owned());
            dispatch(Action::SaveAlias(name.clone()));
            submitted.set(Some(RequestedName::Alias(name)));
        }
    };
    let submit = save.clone();
    let use_system = move || {
        dispatch_system(Action::UseSystemName);
        submitted.set(Some(RequestedName::System));
    };
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(
            input()
                .w(px(160.0))
                .h(px(crate::ui_kit::control_height(29.0)))
                .label("新名称")
                .placeholder("新名称")
                .auto_focus(true)
                .value(move || draft.get())
                .on_change(move |value: &str| {
                    submitted.set(None);
                    draft.set(value.to_owned());
                })
                .on_submit(move |_: &str| submit()),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(
                    action_button_sm("保存", ButtonVariant::Primary, p, save)
                        .disabled(move || !ready.get()),
                )
                .child(when(
                    move || state.with(|snapshot| snapshot.has_device_alias),
                    move || {
                        action_button_xs(
                            "使用机器名",
                            ButtonVariant::Secondary,
                            p,
                            use_system.clone(),
                        )
                        .disabled(move || !state.with(host_ready))
                    },
                ))
                .child(action_button_xs(
                    "取消",
                    ButtonVariant::Ghost,
                    p,
                    move || open.set(false),
                )),
        )
}

fn overview(
    state: Signal<Snapshot>,
    device: Memo<Option<Device>>,
    peer_id: String,
    mode: &DeviceDetailMode,
    tab: Signal<DeviceDetailTab>,
    expanded: Signal<bool>,
    developer_debug: Signal<bool>,
    p: UiPalette,
) -> View {
    let identity = node_identity_row(&peer_id, expanded, p);
    if let DeviceDetailMode::Guest {
        service,
        expires_at,
    } = mode
    {
        if *service == AclService::Notifications {
            return view().child(invalid_peer(p));
        }
        let files = *service == AclService::Files;
        return view()
            .flex_col()
            .gap(px(12.0))
            .child(
                kv_grid(p)
                    .child(kv_grid_cell("受邀服务", service_name(*service), None, p))
                    .child(kv_grid_cell("有效期至", expires_at.clone(), None, p))
                    .child(kv_grid_cell("虚拟组网", "访客模式不可用", None, p)),
            )
            .child(section_block_header("访问范围", p))
            .child(
                row_list(p)
                    .child(
                        row_item(p, true)
                            .child(
                                text("访问仅限此设备和受邀服务。")
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                            )
                            .child(files.then(|| {
                                action_button_sm(
                                    "查看文件",
                                    ButtonVariant::Primary,
                                    p,
                                    move || tab.set(DeviceDetailTab::Files),
                                )
                            })),
                    )
                    .child(identity),
            )
            .child(
                (!files)
                    .then(|| inline_note("当前界面未提供此受邀服务的操作入口。", Tone::Neutral, p)),
            );
    }

    let summary = computed(move || {
        state.with(|snapshot| {
            device.with(|device| {
                device
                    .as_ref()
                    .map(|device| overview_summary(snapshot, device, developer_debug.get()))
            })
        })
    });
    let identity_list = row_list(p)
        .child(dynamic(move || {
            device.with(|d| {
                d.as_ref()
                    .map(|d| row_kv("操作系统", device_os(d), true, p))
            })
        }))
        .child(dynamic(move || {
            summary.with(|s| s.as_ref().map(|s| row_kv("在线状态", &s.presence, true, p)))
        }))
        .child(dynamic(move || {
            summary
                .with(|s| s.as_ref().and_then(|s| s.runtime))
                .map(|runtime| row_kv("运行模式", runtime, true, p))
        }));
    let identity_list = {
        let addresses = computed(move || {
            summary.with(|s| s.as_ref().and_then(|s| s.virtual_addresses.clone()))
        });
        identity_list.child(dynamic(move || {
            addresses
                .get()
                .map(|addresses| virtual_address_row(addresses, p))
        }))
    };
    let remote = computed(move || device.with(|d| d.as_ref().is_some_and(|d| !d.own)));
    let files = computed(move || summary.with(|s| s.as_ref().and_then(|s| s.files.clone())));
    view()
        .flex_col()
        .gap(px(12.0))
        .child(dynamic(move || {
            summary.with(|s| {
                s.as_ref().map(|s| {
                    kv_grid(p)
                        .child(kv_grid_cell(s.connection_label, &s.connection, None, p))
                        .child(kv_grid_cell("通用剪贴板", &s.clipboard, None, p))
                        .child(kv_grid_cell(s.sharing_label, &s.sharing, None, p))
                })
            })
        }))
        .child(section_block_header("设备身份", p))
        .child(identity_list.child(identity))
        .child(when(
            move || remote.get() || files.with(Option::is_some),
            move || {
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .child(section_block_header("设备能力", p))
                    .child(
                        row_list(p)
                            .child(dynamic(move || {
                                files
                                    .get()
                                    .map(|status| row_kv("文件", status, remote.get(), p))
                            }))
                            .child(when(remote, move || {
                                row_item(p, false)
                                    .child(
                                        text("服务授权与链路状态")
                                            .text_size(px(12.5))
                                            .text_color(p.text_2),
                                    )
                                    .child(link_button(
                                        "连接与权限 ›",
                                        p.accent,
                                        p,
                                        move || tab.set(DeviceDetailTab::ConnectionAcl),
                                    ))
                            })),
                    )
            },
        ))
}

#[derive(Clone, PartialEq, Eq)]
struct OverviewSummary {
    connection_label: &'static str,
    connection: String,
    presence: String,
    runtime: Option<&'static str>,
    clipboard: String,
    sharing_label: &'static str,
    sharing: String,
    files: Option<String>,
    virtual_addresses: Option<DeviceVirtualAddresses>,
}

fn virtual_address_row(addresses: DeviceVirtualAddresses, p: UiPalette) -> View {
    let row = row_item(p, true).py(px(10.0)).child(
        text("虚拟组网地址")
            .text_size(px(12.5))
            .text_color(p.text_2),
    );
    row.child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                addresses
                    .ipv4
                    .map(|address| copy_virtual_address("IPv4", address, p)),
            )
            .child(
                addresses
                    .ipv6
                    .map(|address| copy_virtual_address("IPv6", address, p)),
            )
            .child(addresses.stale.then(|| badge("上次读取", Tone::Neutral, p)))
            .child(
                addresses
                    .conflict
                    .then(|| badge("地址冲突", Tone::Amber, p)),
            )
            .child(addresses.conflict.then(|| {
                text(if addresses.stale {
                    "请在「虚拟组网」中刷新状态。"
                } else {
                    "请在该设备的「虚拟组网」中重新申领地址，或通过 CLI 提交新的 salt。"
                })
                .text_size(px(12.0))
                .text_color(p.text_2)
            })),
    )
}

pub(super) fn copy_virtual_address(family: &'static str, address: String, p: UiPalette) -> View {
    let label = if family == "IPv4" {
        "复制 IPv4 地址"
    } else {
        "复制 IPv6 地址"
    };
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .child(
            text(format!("{family}  {address}"))
                .font_family("Consolas, monospace")
                .text_color(p.text_1),
        )
        .child(labeled_icon_button(
            UiIcon::Copy,
            label,
            move || { let _ = element::set_clipboard_text(address.clone()); },
            p,
        ))
}

fn overview_summary(snapshot: &Snapshot, device: &Device, debug: bool) -> OverviewSummary {
    let (connection, online, _) = device_connection(snapshot, device);
    let presence = if online {
        "在线".to_owned()
    } else {
        connection.clone()
    };
    let features = snapshot.host_features.as_ref();
    let virtual_addresses = device_virtual_addresses(snapshot, device);
    if device.own {
        let runtime = match &snapshot.runtime_mode {
            #[cfg(target_os = "android")]
            RuntimeMode::Standalone => "Android 后台服务",
            #[cfg(not(target_os = "android"))]
            RuntimeMode::Standalone => "单进程模式",
            RuntimeMode::ServiceAttached {
                pipe_connected: false,
                ..
            } => "系统服务模式 · 控制连接中断",
            RuntimeMode::ServiceAttached {
                agent_active: false,
                ..
            } => "系统服务模式 · 桌面代理离线",
            RuntimeMode::ServiceAttached { .. } => "系统服务模式 · 桌面代理在线",
        };
        let local_acl = features.and_then(|features| features.local_acl.as_ref());
        let clipboard = snapshot
            .clipboard
            .as_ref()
            .map(|clipboard| clipboard.overview(debug))
            .unwrap_or_else(|| "状态未报告".to_owned());
        let sharing = local_acl.map_or_else(
            || "未读取本机服务".to_owned(),
            |acl| {
                let enabled = acl
                    .services
                    .iter()
                    .filter(|row| row.supported && row.enabled)
                    .count();
                format!("{enabled} 项服务已开启")
            },
        );
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        let files = Some(snapshot.files.overview(debug));
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        let files = None;
        OverviewSummary {
            connection_label: "本机运行状态",
            connection,
            presence,
            runtime: Some(runtime),
            clipboard,
            sharing_label: "对外共享服务",
            sharing,
            files,
            virtual_addresses,
        }
    } else {
        let id = device.id.parse().ok();
        let remote_acl = features.and_then(|features| features.remote_acl.as_ref());
        let (clipboard, sharing) = match (id, remote_acl) {
            (Some(id), Some(acl)) => {
                let services = acl.services.iter().filter(|row| row.provider == id);
                let clipboard = services
                    .clone()
                    .find(|row| row.service == AclService::Clipboard)
                    .map_or("对端状态未报告", |row| {
                        if row.supported == Some(false) {
                            "对端不支持"
                        } else if row.enabled == Some(false) {
                            "对端未开"
                        } else if row.allowed {
                            "本机记录有授权"
                        } else {
                            "本机记录未获授权"
                        }
                    });
                let grants = services.filter(|row| row.allowed).count();
                (
                    clipboard.to_owned(),
                    format!("本机记录有 {grants} 项服务授权"),
                )
            }
            _ => ("对端状态未报告".into(), "未读取对端权限".into()),
        };
        OverviewSummary {
            connection_label: "数据路径",
            connection,
            presence,
            runtime: None,
            clipboard,
            sharing_label: "访问权限状态",
            sharing,
            files: None,
            virtual_addresses,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_tabs_never_include_member_controls() {
        for local in [false, true] {
            assert_eq!(
                detail_tabs(true, local),
                &[
                    (DeviceDetailTab::Overview, "概览"),
                    (DeviceDetailTab::Files, "文件")
                ]
            );
        }
    }
}

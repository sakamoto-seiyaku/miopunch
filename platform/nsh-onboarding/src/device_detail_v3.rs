//! Peer-scoped detail shell. Files and diagnostics are mounted only for the selected tab.

use std::rc::Rc;

use nsh_base::input;
use nsh_core::{Color, element, prelude::*};

use crate::{
    device_services_v3::{forwarding_view, local_services_view, remote_acl_view, service_name},
    devices_v3::{
        DeviceActions, DeviceDetailTab, canonical_id, device_connection, device_mark, device_name,
        host_ready, labeled_icon_button, node_id_text, remote_action_available,
    },
    node::{AclService, Action, Device, RuntimeMode, Snapshot},
    ui_icons::*,
    ui_kit::*,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DeviceDetailMode {
    #[default]
    Member,
    /// The shell must use the live guest grant's provider as the detail peer,
    /// and unmount this route on expiry or revocation.
    #[allow(dead_code, reason = "The host snapshot does not yet expose guest route metadata")]
    Guest {
        service: AclService,
        expires_at: String,
    },
}

#[derive(Clone)]
pub struct DeviceDetailCallbacks {
    pub actions: DeviceActions,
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
    let alias = callbacks.actions.dispatch.clone();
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
                .px(px(20.0))
                .pt(px(14.0))
                .border_b_1()
                .border_b_color(p.border)
                .bg(p.bg_card)
                .child((!guest).then(|| {
                    action_button("← 返回全部设备", ButtonVariant::Ghost, true, move || back(), p).self_start()
                }))
                .child(when(can_render, move || {
                    detail_header(state, device, peer_id.clone(), &mode, alias.clone(), p)
                }))
                .child(when(can_render, move || {
                    dynamic(move || {
                        let tabs = detail_tabs(guest, local.get());
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(6.0))
                            .pb(px(8.0))
                            .role(AccessibilityRole::Tablist)
                            .children(tabs.iter().map(|&(id, label)| {
                                let active = move || active_tab.get() == id;
                                tab_button(label, false, None, move || selected_tab.set(id), p)
                                    .role(Some(AccessibilityRole::Tab))
                                    .selected(active)
                                    .py(px(8.0))
                                    .border_b(px(2.0))
                                    .border_b_color(move || if active() { p.accent } else { Color::TRANSPARENT })
                                    .text_color(move || if active() { p.accent } else { p.text_2 })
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
                        .px(px(20.0))
                        .py(px(16.0))
                        .child(
                            when(can_render, move || {
                                let callbacks = callbacks.clone();
                                let peer_id = pane_peer.clone();
                                let mode = pane_mode.clone();
                                // Only selection or route type changes remount the pane;
                                // live snapshots update the controls inside the pane.
                                dynamic(move || match active_tab.get() {
                                    DeviceDetailTab::Overview => overview(
                                        state, device, peer_id.clone(), &mode, selected_tab,
                                        callbacks.actions.clone(), p,
                                    ).into_element(),
                                    DeviceDetailTab::LocalServices => {
                                        local_services_view(state, callbacks.actions.dispatch.clone(), p)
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
            (LocalServices, "本机服务与白名单"),
            (Diagnostics, "诊断与身份"),
        ]
    } else {
        &[
            (Overview, "概览"),
            (Files, "文件"),
            (Forwarding, "内网与转发"),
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
    mode: &DeviceDetailMode,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let expanded = signal(false);
    let id = canonical_id(&peer_id);
    let copy_id = id.clone();
    let guest = matches!(mode, DeviceDetailMode::Guest { .. });
    let local = computed(move || {
        !guest && device.with(|device| device.as_ref().is_some_and(|row| row.own))
    });
    let rename = signal(false);
    let name = computed(move || {
        device.with(|device| {
            device
                .as_ref()
                .map_or_else(|| "受邀设备".to_owned(), device_name)
        })
    });
    let short = short_node_id(&id);
    view()
        .flex_col()
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(10.0))
                .child(dynamic(move || {
                    device.with(|device| match device {
                        Some(device) => {
                            let (_, _, tone) = state.with(|s| device_connection(s, device));
                            device_mark(device.own, tone, p)
                        }
                        None => device_mark(false, None, p),
                    })
                }))
                .child(
                    text(move || name.get())
                        .text_size(px(17.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(dynamic(move || {
                    if guest {
                        badge("访客受限会话", Tone::Amber, p)
                    } else if local.get() {
                        badge("本机", Tone::Blue, p)
                    } else {
                        badge("远端设备", Tone::Neutral, p)
                    }
                }))
                .child(when(local, move || {
                    action_button(
                        "修改名称",
                        ButtonVariant::Ghost,
                        true,
                        move || rename.set(true),
                        p,
                    )
                    .disabled(move || rename.get() || !state.with(host_ready))
                })),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    text(format!("节点 ID：{short}"))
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
                .child(labeled_icon_button(
                    UiIcon::Copy,
                    "复制节点 ID",
                    move || element::set_clipboard(copy_id.clone()),
                    p,
                )),
        )
        .child(when(expanded, move || {
            let id = id.clone();
            surface_box(p).child(node_id_text(move || id.clone(), p))
        }))
        .child(when(
            move || local.get() && rename.get(),
            move || rename_form(state, name.get_untracked(), rename, dispatch.clone(), p),
        ))
}

fn rename_form(
    state: Signal<Snapshot>,
    name: String,
    open: Signal<bool>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let draft = signal(name);
    let submitted = signal(None::<String>);
    let ready =
        computed(move || state.with(host_ready) && draft.with(|name| !name.trim().is_empty()));
    effect(move || {
        let saved = submitted.with(|submitted| {
            submitted.as_ref().is_some_and(|name| {
                state.with(|snapshot| {
                    snapshot.has_device_alias && snapshot.display_name.as_ref() == Some(name)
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
            submitted.set(Some(name));
        }
    };
    let submit = save.clone();
    let use_system = move || {
        dispatch_system(Action::UseSystemName);
        open.set(false);
    };
    surface_box(p)
        .child(section_header("修改名称", None, p))
        .child(
            input()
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
                    action_button("保存", ButtonVariant::Primary, true, save, p)
                        .disabled(move || !ready.get()),
                )
                .child(when(
                    move || state.with(|snapshot| snapshot.has_device_alias),
                    move || {
                        action_button(
                            "使用机器名",
                            ButtonVariant::Secondary,
                            true,
                            use_system.clone(),
                            p,
                        )
                        .disabled(move || !state.with(host_ready))
                    },
                ))
                .child(action_button(
                    "取消",
                    ButtonVariant::Secondary,
                    true,
                    move || open.set(false),
                    p,
                )),
        )
}

fn overview(
    state: Signal<Snapshot>,
    device: Memo<Option<Device>>,
    peer_id: String,
    mode: &DeviceDetailMode,
    tab: Signal<DeviceDetailTab>,
    actions: DeviceActions,
    p: UiPalette,
) -> View {
    if let DeviceDetailMode::Guest {
        service,
        expires_at,
    } = mode
    {
        let files = *service == AclService::Files;
        return card(p)
            .child(section_header("访问范围", None, p))
            .child(kv_row("受邀服务", service_name(*service), p))
            .child(kv_row("有效期至", expires_at, p))
            .child(inline_note("访问仅限此设备和受邀服务。", Tone::Neutral, p))
            .child(files.then(|| {
                action_button(
                    "查看文件",
                    ButtonVariant::Primary,
                    true,
                    move || tab.set(DeviceDetailTab::Files),
                    p,
                )
                .self_start()
            }))
            .child(
                (!files)
                    .then(|| inline_note("当前界面未提供此受邀服务的操作入口。", Tone::Neutral, p)),
            );
    }

    let local = computed(move || device.with(|device| device.as_ref().is_some_and(|row| row.own)));
    let summary = computed(move || {
        state.with(|snapshot| {
            device.with(|device| {
                device
                    .as_ref()
                    .map(|device| overview_summary(snapshot, device))
            })
        })
    });
    let can_view = computed(move || {
        state.with(|snapshot| {
            device.with(|device| {
                device.as_ref().is_some_and(|device| {
                    remote_action_available(snapshot, device, AclService::DesktopStream)
                })
            })
        })
    });
    let can_send = computed(move || {
        state.with(|snapshot| {
            device.with(|device| {
                device.as_ref().is_some_and(|device| {
                    remote_action_available(snapshot, device, AclService::Files)
                })
            })
        })
    });
    view()
        .flex_col()
        .gap(px(18.0))
        .child(dynamic(move || {
            summary.get().map(|summary| {
                card(p)
                    .child(section_header("设备状态", None, p))
                    .child(kv_row(summary.connection_label, summary.connection, p))
                    .child(
                        summary
                            .runtime
                            .map(|runtime| kv_row("运行模式", runtime, p)),
                    )
                    .child(kv_row("通用剪贴板", summary.clipboard, p))
                    .child(kv_row(summary.sharing_label, summary.sharing, p))
                    .child(summary.files.map(|files| kv_row("文件", files, p)))
            })
        }))
        .child(
            when(local, move || {
                action_button(
                    "管理服务",
                    ButtonVariant::Primary,
                    true,
                    move || tab.set(DeviceDetailTab::LocalServices),
                    p,
                )
                .self_start()
            })
            .otherwise(move || {
                let file_peer = peer_id.clone();
                let desktop_peer = peer_id.clone();
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(actions.view_desktop.clone().map(|view| {
                        action_button(
                            "看桌面",
                            ButtonVariant::Primary,
                            true,
                            move || view(desktop_peer.clone()),
                            p,
                        )
                        .disabled(move || !can_view.get())
                    }))
                    .child(actions.send_files.clone().map(|send| {
                        action_button(
                            "发文件",
                            ButtonVariant::Secondary,
                            true,
                            move || send(file_peer.clone()),
                            p,
                        )
                        .disabled(move || !can_send.get())
                    }))
                    .child(action_button(
                        "连接与权限 ›",
                        ButtonVariant::Ghost,
                        true,
                        move || tab.set(DeviceDetailTab::ConnectionAcl),
                        p,
                    ))
            }),
        )
}

#[derive(Clone, PartialEq, Eq)]
struct OverviewSummary {
    connection_label: &'static str,
    connection: String,
    runtime: Option<&'static str>,
    clipboard: String,
    sharing_label: &'static str,
    sharing: String,
    files: Option<String>,
}

fn overview_summary(snapshot: &Snapshot, device: &Device) -> OverviewSummary {
    let (connection, _, _) = device_connection(snapshot, device);
    let features = snapshot.host_features.as_ref();
    if device.own {
        let runtime = match &snapshot.runtime_mode {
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
            .map(|clipboard| clipboard.diagnostic().slot.status)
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
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let files = Some(snapshot.files.diagnostic().slot.status);
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        let files = None;
        OverviewSummary {
            connection_label: "本机运行状态",
            connection,
            runtime: Some(runtime),
            clipboard,
            sharing_label: "对外共享服务",
            sharing,
            files,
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
            runtime: None,
            clipboard,
            sharing_label: "访问权限状态",
            sharing,
            files: None,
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
